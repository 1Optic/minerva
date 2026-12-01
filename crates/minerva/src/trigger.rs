use std::fmt::{self, Display};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use log::{debug, error, trace};
use regex::Regex;

use pg_query::{DeparseOptions, ParseResult, parse as parse_sql, parse_plpgsql};
use postgres_types::ToSql;
use serde::{Deserialize, Serialize};

use chrono::{DateTime, Timelike, Utc};
use postgres_protocol::escape::{escape_identifier, escape_literal};
use tokio_postgres::{Client, GenericClient, Row, Transaction};

use async_trait::async_trait;

use crate::change::Changed;
use crate::interval::parse_interval;

use super::change::{Change, ChangeResult};
use super::error::{ConfigurationError, DatabaseError, Error, RuntimeError};
use super::notification_store::notification_store_exists;

type PostgresName = String;

#[derive(thiserror::Error, Debug)]
pub enum TriggerError {
    #[error("Database error: {0}")]
    DatabaseError(DatabaseError),
    #[error("Not found: {0}")]
    NotFound(DatabaseError),
    #[error("Granularity error: {0}")]
    GranularityError(String),
    #[error("Function error: {0}")]
    FunctionError(String),
}

impl From<DatabaseError> for TriggerError {
    fn from(e: DatabaseError) -> TriggerError {
        TriggerError::DatabaseError(e)
    }
}

impl TriggerError {
    #[must_use]
    pub fn to_database_error(self) -> DatabaseError {
        match self {
            TriggerError::DatabaseError(e) => e,
            TriggerError::NotFound(e) => e,
            TriggerError::GranularityError(granularity) => {
                DatabaseError::from_msg(format!("Unable to parse granularity {granularity}"))
            }
            TriggerError::FunctionError(function) => {
                DatabaseError::from_msg(format!("Unable to load function {function}"))
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct KPIDataColumn {
    pub name: String,
    pub data_type: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Threshold {
    pub name: String,
    pub data_type: String,
    pub value: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TrendStoreLink {
    pub part_name: String,
    pub mapping_function: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MappingFunction {
    pub name: String,
    pub source: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Trigger {
    pub name: PostgresName,
    pub kpi_data: Vec<KPIDataColumn>,
    pub kpi_function: String,
    pub thresholds: Vec<Threshold>,
    pub condition: String,
    pub weight: String,
    pub notification: String,
    pub tags: Vec<String>,
    pub fingerprint: String,
    pub notification_store: String,
    pub data: String,
    pub trend_store_links: Vec<TrendStoreLink>,
    pub mapping_functions: Vec<MappingFunction>,
    pub description: String,
    #[serde(with = "humantime_serde")]
    pub granularity: Duration,
    pub enabled: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FileTrigger {
    pub name: PostgresName,
    pub kpi_data: Vec<KPIDataColumn>,
    pub kpi_function: String,
    pub thresholds: Vec<Threshold>,
    pub condition: String,
    pub weight: String,
    pub notification: String,
    pub tags: Vec<String>,
    pub fingerprint: String,
    pub notification_store: String,
    pub data: String,
    pub trend_store_links: Vec<TrendStoreLink>,
    pub mapping_functions: Vec<MappingFunction>,
    pub description: String,
    #[serde(with = "humantime_serde")]
    pub granularity: Duration,
    pub enabled: Option<bool>,
}

impl fmt::Display for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Trigger({})", self.name,)
    }
}

fn equal_parse_result(first: &ParseResult, second: &ParseResult) -> bool {
    first
        .protobuf
        .nodes()
        .iter()
        .zip(second.protobuf.nodes())
        .all(|(first_node, second_node)| {
            first_node.0.deparse(DeparseOptions::default())
                == second_node.0.deparse(DeparseOptions::default())
        })
}

fn function_name(mapping_function: String) -> String {
    let regex = Regex::new(r"\.(?P<function_name>.+)\(").unwrap();
    match regex.captures(&mapping_function) {
        Some(capture) => capture.name("function_name").unwrap().as_str().to_string(),
        None => mapping_function,
    }
}

impl Trigger {
    fn kpi_function(&self) -> String {
        format!(
            "CREATE OR REPLACE FUNCTION trigger_rule.{}(timestamp with time zone) RETURNS SETOF trigger_rule.{} AS $function$\n{}\n$function$ LANGUAGE plpgsql STABLE",
            escape_identifier(&format!("{}_kpi", self.name)),
            escape_identifier(&format!("{}_kpi", self.name)),
            self.kpi_function,
        )
    }

    fn compare_data_types(&self, data_type: &str, other_data_type: &str) -> bool {
        let data_type = data_type.to_lowercase();
        let other_data_type = other_data_type.to_lowercase();

        if data_type == other_data_type {
            return true;
        }

        // Handle cases where the data types are equivalent but have different representations
        matches!(
            (data_type.as_str(), other_data_type.as_str()),
            ("int2", "smallint")
                | ("smallint", "int2")
                | ("int4", "integer")
                | ("integer", "int4")
                | ("int4", "int")
                | ("int", "int4")
                | ("int", "integer")
                | ("integer", "int")
                | ("int8", "bigint")
                | ("bigint", "int8")
                | ("float4", "float")
                | ("float", "float4")
                | ("float8", "double precision")
                | ("double precision", "float8")
                | ("numeric", "decimal")
                | ("decimal", "numeric")
                | ("bool", "boolean")
                | ("boolean", "bool")
                | ("varchar", "character varying")
                | ("character varying", "varchar")
                | ("char", "character")
                | ("character", "char")
                | ("text", "string")
                | ("string", "text")
                | ("timestamptz", "timestamp with timezone")
                | ("timestamp with timezone", "timestamptz")
        )
    }

    pub fn differences(&self, other: &Trigger, include_unprovisioned: bool) -> Vec<String> {
        let mut changes = Vec::new();
        // We need to use the experimental plpgsql parsing because the fingerprinting does not
        // yet work for plpgsql code.
        let this_kpi_json = parse_plpgsql(&self.kpi_function()).unwrap();
        let other_kpi_json = parse_plpgsql(&other.kpi_function()).unwrap();
        if !this_kpi_json.eq(&other_kpi_json) {
            changes.push("change kpi_function".to_string());
        }

        for threshold in &self.thresholds {
            match other
                .thresholds
                .iter()
                .find(|other_threshold| threshold.name == other_threshold.name)
            {
                Some(other_threshold) => {
                    if include_unprovisioned
                        & (!self
                            .compare_data_types(&threshold.data_type, &other_threshold.data_type)
                            || threshold.value != other_threshold.value)
                    {
                        changes.push(format!("change threshold {}", threshold.name));
                    }
                }
                None => {
                    changes.push(format!("remove threshold {}", threshold.name));
                }
            }
        }

        for threshold in &other.thresholds {
            if !self
                .thresholds
                .iter()
                .any(|self_threshold| threshold.name == self_threshold.name)
            {
                changes.push(format!("add threshold {}", threshold.name));
            }
        }

        let regex = Regex::new(r"(?s)SELECT\s*\(.*\)").unwrap();
        let this_condition = match regex.captures(&self.condition) {
            Some(_capture) => self.condition.clone().trim().to_string(),
            None => format!("SELECT ({})", self.condition.trim()),
        };
        let other_condition = match regex.captures(&other.condition) {
            Some(_capture) => other.condition.clone().trim().to_string(),
            None => format!("SELECT ({})", other.condition.trim()),
        };
        let this_condition_json = parse_sql(&this_condition, 0).unwrap();
        let other_condition_json = parse_sql(&other_condition, 0).unwrap();
        if !equal_parse_result(&this_condition_json, &other_condition_json) {
            changes.push("change condition".to_string());
        }

        let this_weight = match regex.captures(&self.weight) {
            Some(_capture) => self.weight.clone().trim().to_string(),
            None => format!("SELECT ({})", self.weight.trim()),
        };
        let other_weight = match regex.captures(&other.weight) {
            Some(_capture) => other.weight.clone().trim().to_string(),
            None => format!("SELECT ({})", other.weight.trim()),
        };
        let this_weight_json = parse_sql(&this_weight, 0).unwrap();
        let other_weight_json = parse_sql(&other_weight, 0).unwrap();
        if !equal_parse_result(&this_weight_json, &other_weight_json) {
            changes.push("change weight".to_string());
        }

        let this_notification = match regex.captures(&self.notification) {
            Some(_capture) => self.notification.clone().trim().to_string(),
            None => format!("SELECT ({})::text", self.notification),
        };
        let other_notification = match regex.captures(&other.notification) {
            Some(_capture) => other.notification.clone().trim().to_string(),
            None => format!("SELECT ({})::text", other.notification.trim()),
        };
        let this_notification_json = parse_sql(&this_notification, 0).unwrap();
        let other_notification_json = parse_sql(&other_notification, 0).unwrap();
        if !equal_parse_result(&this_notification_json, &other_notification_json) {
            changes.push("change notification".to_string());
        }

        // Not comparing fingerprints for now, as those are not in use
        // let this_fingerprint_json = parse_sql(&self.fingerprint).unwrap();
        // let other_fingerprint_json = parse_sql(&other.fingerprint).unwrap();
        // if !equal_parse_result(&this_fingerprint_json, &other_fingerprint_json) {
        //     changes.push("change fingerprint".to_string());
        // }

        if self.notification_store != other.notification_store {
            changes.push("change notification store".to_string());
        }

        // If JSON is created from the database, it is a full function definition,
        // but if it is created from a file, it is just the part within a SELECT ... INTO
        let re = Regex::new(r"(?s)SELECT\s*\((?P<datastring>.*)\)\s*INTO").unwrap();
        let datastring = match re.captures(&self.data) {
            Some(capture) => capture.name("datastring").unwrap().as_str().to_string(),
            None => self.data.clone(),
        };

        if datastring != other.data {
            changes.push("change data".to_string());
        }

        for trend_store_link in &self.trend_store_links {
            match other
                .trend_store_links
                .iter()
                .find(|other_trend_store_link| {
                    trend_store_link.part_name == other_trend_store_link.part_name
                }) {
                Some(other_trend_store_link) => {
                    if function_name(trend_store_link.mapping_function.clone())
                        != function_name(other_trend_store_link.mapping_function.clone())
                    {
                        changes.push(format!(
                            "change mapping function for trend store link {}",
                            trend_store_link.part_name
                        ));
                    }
                }
                None => {
                    changes.push(format!(
                        "remove trend store link {}",
                        trend_store_link.part_name
                    ));
                }
            }
        }
        for trend_store_link in &other.trend_store_links {
            if !self.trend_store_links.iter().any(|self_trend_store_link| {
                trend_store_link.part_name == self_trend_store_link.part_name
            }) {
                changes.push(format!(
                    "add trend store link {}",
                    trend_store_link.part_name
                ));
            }
        }

        for mapping_function in &self.mapping_functions {
            match other
                .mapping_functions
                .iter()
                .find(|other_mapping_function| mapping_function.name == other_mapping_function.name)
            {
                Some(other_mapping_function) => {
                    if function_name(mapping_function.source.clone())
                        != function_name(other_mapping_function.source.clone())
                    {
                        changes.push(format!(
                            "change source for mapping function {}",
                            mapping_function.name
                        ))
                    }
                }
                None => {
                    changes.push(format!("remove mapping function {}", mapping_function.name));
                }
            }
        }
        for mapping_function in &other.mapping_functions {
            if !self.mapping_functions.iter().any(|self_mapping_function| {
                mapping_function.name == self_mapping_function.name
                    && function_name(mapping_function.source.clone())
                        == function_name(self_mapping_function.source.clone())
            }) {
                changes.push(format!("add mapping function {}", mapping_function.name));
            }
        }

        if self.granularity != other.granularity {
            changes.push("change granularity".to_string());
        }

        changes
    }
}

impl FileTrigger {
    fn full_trigger(&self) -> Trigger {
        Trigger {
            name: self.name.clone(),
            kpi_data: self.kpi_data.clone(),
            kpi_function: self.kpi_function.clone(),
            thresholds: self.thresholds.clone(),
            condition: self.condition.clone(),
            weight: self.weight.clone(),
            notification: self.notification.clone(),
            tags: self.tags.clone(),
            fingerprint: self.fingerprint.clone(),
            notification_store: self.notification_store.clone(),
            data: self.data.clone(),
            trend_store_links: self.trend_store_links.clone(),
            mapping_functions: self.mapping_functions.clone(),
            description: self.description.clone(),
            granularity: self.granularity,
            enabled: self.enabled.unwrap_or(true),
        }
    }
}

/// Basic trigger representation for e.g. showing list of available triggers
pub struct TriggerRepr {
    pub name: String,
    pub notification_store: String,
    pub granularity: String,
    pub default_interval: String,
    pub description: String,
    pub enabled: bool,
}

pub async fn list_triggers(conn: &mut Client) -> Result<Vec<TriggerRepr>, String> {
    let query = concat!(
        "SELECT name, ns::text, granularity::text, default_interval::text, description, enabled ",
        "FROM trigger.rule ",
        "LEFT JOIN notification_directory.notification_store ns ON ns.id = notification_store_id",
    );

    let result = conn.query(query, &[]).await.unwrap();

    let triggers: Result<Vec<TriggerRepr>, String> = result
        .into_iter()
        .map(|row: Row| {
            let name: String = row
                .try_get(0)
                .map_err(|e| format!("could not retrieve name: {e}"))?;
            let notification_store: Option<String> = row
                .try_get(1)
                .map_err(|e| format!("could not retrieve notification store name: {e}"))?;
            let granularity: Option<String> = row
                .try_get(2)
                .map_err(|e| format!("could not retrieve granularity: {e}"))?;
            let default_interval: Option<String> = row
                .try_get(3)
                .map_err(|e| format!("could not retrieve default interval: {e}"))?;
            let description: Option<String> = row
                .try_get(4)
                .map_err(|e| format!("could not retrieve description: {e}"))?;
            let enabled: bool = row
                .try_get(5)
                .map_err(|e| format!("could not retrieve enabled: {e}"))?;

            let trigger_row = TriggerRepr {
                name,
                notification_store: notification_store.unwrap_or("UNDEFINED".into()),
                granularity: granularity.unwrap_or("UNDEFINED".into()),
                default_interval: default_interval.unwrap_or("UNDEFINED".into()),
                description: description.unwrap_or_default(),
                enabled,
            };
            Ok(trigger_row)
        })
        .collect();

    triggers
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type")]
pub struct AddTrigger {
    pub trigger: Trigger,
    pub verify: bool,
}

impl fmt::Display for AddTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AddTrigger({})", self.trigger)
    }
}

const MAX_TRIGGER_NAME_LENGTH: usize = 45;

impl AddTrigger {
    async fn apply1(&self, transaction: &mut Transaction<'_>) -> Result<(), Error> {
        trace!("Adding trigger (part 1)");
        if self.trigger.name.len() > MAX_TRIGGER_NAME_LENGTH {
            error!("Trigger name too long: {}", self.trigger.name);
            return Err(Error::Configuration(ConfigurationError::from_msg(format!(
                "Trigger name too long ({} > {})",
                self.trigger.name.len(),
                MAX_TRIGGER_NAME_LENGTH
            ))));
        }

        let query = "SET citus.multi_shard_modify_mode TO 'sequential';";
        transaction.execute(query, &[]).await?;

        create_type(&self.trigger, transaction).await?;
        trace!("Type created");

        create_kpi_function(&self.trigger, transaction).await?;
        trace!("KPI function created");

        create_rule(&self.trigger, transaction).await?;
        trace!("Rule created");

        set_weight(&self.trigger, transaction).await?;
        trace!("Weight set");

        set_tags(&self.trigger.name, &self.trigger.tags, transaction).await?;
        trace!("Tags set");

        set_fingerprint_function(&self.trigger, transaction).await?;
        trace!("Fingerprint function set");

        Ok(())
    }

    async fn apply2(&self, transaction: &mut Transaction<'_>) -> Result<Option<String>, Error> {
        trace!("Adding trigger (part 2)");
        if self.trigger.name.len() > MAX_TRIGGER_NAME_LENGTH {
            error!("Trigger name too long: {}", self.trigger.name);
            return Err(Error::Configuration(ConfigurationError::from_msg(format!(
                "Trigger name too long ({} > {})",
                self.trigger.name.len(),
                MAX_TRIGGER_NAME_LENGTH
            ))));
        }

        let query = "SET citus.multi_shard_modify_mode TO 'sequential';";
        transaction.execute(query, &[]).await?;

        set_thresholds(&self.trigger, transaction).await?;
        trace!("Thresholds set");

        set_condition(&self.trigger, transaction).await?;
        trace!("Condition set");

        define_notification_message(&self.trigger, transaction).await?;
        trace!("Notification message defined");

        define_notification_data(&self.trigger, transaction).await?;
        trace!("Notification data defined");

        create_mapping_functions(&self.trigger, transaction).await?;
        trace!("Mapping functions created");

        link_trend_stores(&self.trigger, transaction).await?;
        trace!("Trend stores linked");

        set_description(&self.trigger, transaction).await?;
        trace!("Description set");

        set_enabled(transaction, &self.trigger.name, self.trigger.enabled).await?;
        trace!("Enabled/disabled set");

        if self.verify {
            trace!("Doing verification");
            Ok(Some(run_checks(&self.trigger.name, transaction).await?))
        } else {
            Ok(None)
        }
    }
}

#[async_trait]
#[typetag::serde]
impl Change for AddTrigger {
    async fn apply(&self, client: &mut Client) -> ChangeResult {
        let mut tx1 = client.transaction().await?;
        self.apply1(&mut tx1).await?;
        tx1.commit().await?;

        let mut tx2 = client.transaction().await?;
        let check_result = self.apply2(&mut tx2).await?;
        tx2.commit().await?;

        Ok(Box::new(AddedTrigger {
            trigger_name: self.trigger.name.clone(),
            check_result,
        }))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type")]
pub struct AddedTrigger {
    pub trigger_name: String,
    pub check_result: Option<String>,
}

impl Display for AddedTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.check_result {
            Some(result) => {
                write!(f, "Created trigger '{}': {}", self.trigger_name, result)
            }
            None => {
                write!(f, "Created trigger '{}'", self.trigger_name)
            }
        }
    }
}

#[typetag::serde]
impl Changed for AddedTrigger {
    fn revert(&self) -> Option<Box<dyn Change>> {
        Some(Box::new(DeleteTrigger {
            trigger_name: self.trigger_name.clone(),
        }))
    }
}

async fn create_type<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    client: &mut T,
) -> Result<String, Error> {
    let type_name = format!("{}_kpi", trigger.name);

    let query = format!(
        "DROP TYPE IF EXISTS trigger_rule.{} CASCADE",
        escape_identifier(&type_name),
    );

    client.execute(&query, &[]).await.map_err(|e| {
        DatabaseError::from_msg(format!("Error removing KPI type before re-creating: {e}"))
    })?;

    let mut cols: Vec<(String, String)> = vec![
        (String::from("entity_id"), String::from("integer")),
        (
            String::from("timestamp"),
            String::from("timestamp with time zone"),
        ),
    ];

    for data_column in &trigger.kpi_data {
        cols.push((data_column.name.clone(), data_column.data_type.clone()));
    }

    let column_spec = cols
        .iter()
        .map(|(name, data_type)| format!("{} {}", escape_identifier(name), data_type))
        .collect::<Vec<String>>()
        .join(", ");

    let query = format!(
        "CREATE TYPE trigger_rule.{} AS ({})",
        escape_identifier(&type_name),
        column_spec,
    );

    client
        .execute(&query, &[])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error creating KPI type: {e}")))?;

    Ok(format!("Added KPI type for trigger '{}'", trigger.name))
}

async fn cleanup_rule<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    client: &mut T,
) -> Result<String, Error> {
    let query = "SELECT trigger.cleanup_rule(rule) FROM trigger.rule WHERE name = $1";

    client
        .execute(query, &[&trigger.name])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error cleaning up rule: {e}")))?;

    Ok(format!("Cleaned up rule for trigger '{}'", trigger.name))
}

async fn rename_trigger<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    old_name: &str,
    client: &mut T,
) -> Result<String, Error> {
    let query = "UPDATE trigger.rule SET name = $1 WHERE name = $2";

    client
        .execute(query, &[&trigger.name, &old_name])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error renaming trigger: {e}")))?;

    Ok(format!(
        "Renamed trigger '{}' to '{}'",
        old_name, trigger.name
    ))
}

async fn create_kpi_function<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    client: &mut T,
) -> Result<String, Error> {
    let function_name = format!("{}_kpi", trigger.name);
    let type_name = format!("{}_kpi", trigger.name);

    let query = format!(
        "CREATE FUNCTION trigger_rule.{}(timestamp with time zone) RETURNS SETOF trigger_rule.{} AS $trigger${}$trigger$ LANGUAGE plpgsql STABLE;",
        escape_identifier(&function_name),
        escape_identifier(&type_name),
        trigger.kpi_function,
    );

    client
        .execute(&query, &[])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error creating KPI function: {e}")))?;

    Ok(format!("Added KPI function for trigger '{}'", trigger.name))
}

async fn create_rule<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    client: &mut T,
) -> Result<String, Error> {
    let query = format!(
        "SELECT * FROM trigger.create_rule($1, array[{}]::trigger.threshold_def[])",
        trigger
            .thresholds
            .iter()
            .map(|threshold| {
                format!(
                    "({}, {})",
                    escape_literal(&threshold.name),
                    escape_literal(&threshold.data_type)
                )
            })
            .collect::<Vec<String>>()
            .join(",")
    );

    client
        .execute(&query, &[&trigger.name])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error creating rule: {e}")))?;

    if !notification_store_exists(client, &trigger.notification_store).await? {
        return Err(Error::Configuration(ConfigurationError::from_msg(format!(
            "Error creating rule: No notification store found named '{}'",
            trigger.notification_store
        ))));
    }

    let query = concat!(
        "UPDATE trigger.rule ",
        "SET notification_store_id = notification_store.id, ",
        "granularity = $1::text::interval ",
        "FROM notification_directory.notification_store ",
        "JOIN directory.data_source ",
        "ON data_source.id = notification_store.data_source_id ",
        "WHERE rule.name = $2 AND data_source.name = $3",
    );

    client
        .execute(
            query,
            &[
                &humantime::format_duration(trigger.granularity).to_string(),
                &trigger.name,
                &trigger.notification_store,
            ],
        )
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error creating rule: {e}")))?;

    Ok(format!("Added rule for trigger '{}'", trigger.name))
}

async fn setup_rule<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    client: &mut T,
) -> Result<String, Error> {
    let query = format!(
        "SELECT trigger.setup_rule(rule, array[{}]::trigger.threshold_def[]) FROM trigger.rule WHERE name = $1",
        trigger
            .thresholds
            .iter()
            .map(|threshold| {
                format!(
                    "({}, {})",
                    escape_literal(&threshold.name),
                    escape_literal(&threshold.data_type)
                )
            })
            .collect::<Vec<String>>()
            .join(",")
    );

    client
        .execute(&query, &[&trigger.name])
        .await
        .map_err(|e| {
            DatabaseError::from_msg(format!("Error setting up rule: {e}\nStatement: {query}"))
        })?;

    let query = concat!(
        "UPDATE trigger.rule ",
        "SET notification_store_id = notification_store.id, ",
        "granularity = $1::text::interval ",
        "FROM notification_directory.notification_store ",
        "JOIN directory.data_source ",
        "ON data_source.id = notification_store.data_source_id ",
        "WHERE rule.name = $2 AND data_source.name = $3",
    );

    client
        .execute(
            query,
            &[
                &humantime::format_duration(trigger.granularity).to_string(),
                &trigger.name,
                &trigger.notification_store,
            ],
        )
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error creating rule: {e}")))?;

    Ok(format!("Added rule for trigger '{}'", trigger.name))
}

async fn set_weight<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    client: &mut T,
) -> Result<String, Error> {
    let query = "SELECT trigger.set_weight($1::name, $2::text)";

    client
        .execute(query, &[&trigger.name, &trigger.weight])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error setting weight: {e}")))?;

    Ok(format!("Set weight for trigger '{}'", trigger.name))
}

async fn set_tags<T: GenericClient + Sync + Send>(
    trigger_name: &String,
    tags: &Vec<String>,
    client: &mut T,
) -> Result<String, Error> {
    let query =
        "SELECT trigger.set_tags(id, $2::text[], 'prepared') FROM trigger.rule WHERE name = $1";
    client
        .execute(query, &[&trigger_name, &tags])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error setting tags: {e}")))?;

    Ok(format!("Set tags for trigger '{}'", trigger_name))
}

async fn set_fingerprint_function<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    _client: &mut T,
) -> Result<String, Error> {
    // Because fingerprint functions are currently not in use, this has not been implemented yet.
    Ok(format!(
        "Setting fingerprint function for trigger '{}' skipped",
        trigger.name
    ))
}

pub async fn set_thresholds<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    client: &mut T,
) -> Result<String, Error> {
    let function_name = format!("{}_set_thresholds", trigger.name);
    let function_args = trigger
        .thresholds
        .iter()
        .map(|threshold| threshold.value.clone())
        .collect::<Vec<String>>()
        .join(",");

    let query = format!(
        "SELECT trigger_rule.{}({})",
        escape_identifier(&function_name),
        function_args,
    );

    client
        .execute(&query, &[])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error setting thresholds: {e}")))?;

    Ok(format!("Set thresholds for trigger '{}'", trigger.name))
}

async fn set_condition<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    client: &mut T,
) -> Result<String, Error> {
    let query = "SELECT trigger.set_condition(rule, $1) FROM trigger.rule WHERE name = $2";

    client
        .execute(query, &[&trigger.condition, &trigger.name])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error setting condition: {e}")))?;

    Ok(format!("Set condition for trigger '{}'", trigger.name))
}

async fn define_notification_message<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    client: &mut T,
) -> Result<String, Error> {
    let query = "SELECT trigger.define_notification_message($1, $2)";
    debug!(
        "query: SELECT trigger.define_notification_message('{}', '{}')",
        trigger.name, trigger.notification
    );

    client
        .execute(query, &[&trigger.name, &trigger.notification])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error setting message: {e}")))?;

    Ok(format!("Set message for trigger '{}'", trigger.name))
}

async fn define_notification_data<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    client: &mut T,
) -> Result<String, Error> {
    let query = "SELECT trigger.define_notification_data($1, $2)";

    client
        .execute(query, &[&trigger.name, &trigger.data])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error setting data: {e}")))?;

    Ok(format!("Set data for trigger '{}'", trigger.name))
}

async fn drop_notification_data_function<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    client: &mut T,
) -> Result<String, Error> {
    let function_name = format!("{}_notification_data", trigger.name);

    let query = format!(
        "DROP FUNCTION IF EXISTS trigger_rule.{}(timestamp with time zone);",
        escape_identifier(&function_name),
    );

    client
        .execute(&query, &[])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error dropping data function: {e}")))?;

    Ok(format!(
        "Dropped data function for trigger '{}'",
        trigger.name
    ))
}

async fn create_mapping_functions<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    client: &mut T,
) -> Result<String, Error> {
    for mapping_function in &trigger.mapping_functions {
        let query = format!(
            "CREATE FUNCTION trend.{}(timestamp with time zone) RETURNS SETOF timestamp with time zone AS $${}$$ LANGUAGE sql STABLE",
            escape_identifier(&mapping_function.name),
            mapping_function.source,
        );

        client.execute(&query, &[]).await.map_err(|e| {
            DatabaseError::from_msg(format!("Error creating mapping function: {e}"))
        })?;
    }

    Ok(format!(
        "Created mapping functions for trigger '{}'",
        trigger.name
    ))
}

async fn link_trend_stores<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    client: &mut T,
) -> Result<String, Error> {
    for trend_store_link in &trigger.trend_store_links {
        let mapping_function = format!(
            "trend.{}(timestamp with time zone)",
            escape_identifier(&trend_store_link.mapping_function),
        );

        let query = concat!(
            "INSERT INTO trigger.rule_trend_store_link(",
            "rule_id, trend_store_part_id, timestamp_mapping_func",
            ") ",
            "SELECT rule.id, trend_store_part.id, $1::text::regprocedure ",
            "FROM trigger.rule, trend_directory.trend_store_part ",
            "WHERE rule.name = $2 AND trend_store_part.name = $3",
        );

        client
            .execute(
                query,
                &[
                    &mapping_function,
                    &trigger.name,
                    &trend_store_link.part_name,
                ],
            )
            .await
            .map_err(|e| DatabaseError::from_msg(format!("Error linking trend store: {e}")))?;
    }

    Ok(format!(
        "Linked trend stores for trigger '{}'",
        trigger.name
    ))
}

async fn set_description<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    client: &mut T,
) -> Result<String, Error> {
    let query = "UPDATE trigger.rule SET description = $1 WHERE name = $2";

    client
        .execute(query, &[&trigger.description, &trigger.name])
        .await
        .map_err(|e| {
            DatabaseError::from_msg(format!(
                "Error setting description of trigger '{}': {}",
                trigger.name, e
            ))
        })?;

    Ok(format!(
        "Set description of trigger '{}' to '{}'",
        trigger.name, trigger.description,
    ))
}

pub async fn set_enabled<T: GenericClient + Sync + Send>(
    client: &mut T,
    trigger_name: &str,
    enabled: bool,
) -> Result<(), Error> {
    let query = "UPDATE trigger.rule SET enabled = $1 WHERE name = $2";

    client
        .execute(query, &[&enabled, &trigger_name])
        .await
        .map_err(|e| {
            DatabaseError::from_msg(format!(
                "Error setting enabled state of trigger '{trigger_name}': {e}"
            ))
        })?;

    Ok(())
}

/// Truncate a reference timestamp to the nearest timestamp for a specified granularity.
fn truncate_timestamp_for_granularity<Tz>(
    granularity: Duration,
    ref_timestamp: &DateTime<Tz>,
) -> Result<DateTime<Tz>, Error>
where
    Tz: chrono::TimeZone,
{
    let granularity_text: String = humantime::format_duration(granularity).to_string();

    match granularity_text.as_str() {
        "15m" => {
            let date = ref_timestamp.date_naive();

            let gran_minutes: u32 = 15;

            let time = ref_timestamp.time();

            let remainder = time.minute() % gran_minutes;

            let minutes = time.minute() - remainder;

            let timestamp = date
                .and_hms_opt(ref_timestamp.time().hour(), minutes, 0)
                .unwrap()
                .and_local_timezone(ref_timestamp.timezone())
                .unwrap();

            Ok(timestamp)
        }
        "1h" => {
            let date = ref_timestamp.date_naive();

            let timestamp = date
                .and_hms_opt(ref_timestamp.time().hour(), 0, 0)
                .unwrap()
                .and_local_timezone(ref_timestamp.timezone())
                .unwrap();

            Ok(timestamp)
        }
        "1day" => {
            let date = ref_timestamp.date_naive();

            let timestamp = date
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_local_timezone(ref_timestamp.timezone())
                .unwrap();

            Ok(timestamp)
        }
        "7days" => {
            let date = ref_timestamp.date_naive();

            let timestamp = date
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_local_timezone(ref_timestamp.timezone())
                .unwrap();

            Ok(timestamp)
        }
        _ => Err(Error::Runtime(RuntimeError::from_msg(format!(
            "Unsupported granularity: {}",
            granularity_text
        )))),
    }
}

pub async fn trigger_exists<T: GenericClient + Sync + Send>(
    trigger_name: &str,
    client: &mut T,
) -> Result<bool, Error> {
    let query = "SELECT EXISTS (SELECT * FROM trigger.rule WHERE name = $1)";
    let row = client
        .query_one(query, &[&trigger_name])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error running check: {e}")))?;

    let result: bool = row.get(0);

    Ok(result)
}

async fn run_checks<T: GenericClient + Sync + Send>(
    trigger_name: &str,
    client: &mut T,
) -> Result<String, Error> {
    let result = load_trigger(client, trigger_name).await;

    match result {
        Err(e) => Err(Error::Database(e.to_database_error())),
        Ok(trigger) => {
            let query = format!(
                "SELECT * FROM trigger_rule.{}($1::timestamptz)",
                escape_identifier(trigger_name)
            );

            let reference_timestamp = chrono::offset::Local::now();

            let check_timestamp =
                truncate_timestamp_for_granularity(trigger.granularity, &reference_timestamp)?;

            client
                .execute(&query, &[&check_timestamp])
                .await
                .map_err(|e| DatabaseError::from_msg(format!("Error running check: {e}")))?;

            Ok(format!(
                "Checks run successfully for '{}': '{}'",
                trigger_name, check_timestamp
            ))
        }
    }
}
async fn unlink_trend_stores<T: GenericClient + Sync + Send>(
    trigger: &Trigger,
    client: &mut T,
) -> Result<String, Error> {
    let query = "DELETE FROM trigger.rule_trend_store_link USING trigger.rule WHERE rule_id = rule.id AND rule.name = $1";

    client
        .execute(query, &[&trigger.name])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error unlinking trend stores: {e}")))?;

    Ok(format!(
        "Unlinked trend stores for trigger '{}'",
        trigger.name
    ))
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type")]
pub struct DeleteTrigger {
    pub trigger_name: String,
}

impl fmt::Display for DeleteTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeleteTrigger({})", self.trigger_name)
    }
}

#[async_trait]
#[typetag::serde]
impl Change for DeleteTrigger {
    async fn apply(&self, client: &mut Client) -> ChangeResult {
        let mut tx = client.transaction().await?;

        let trigger = load_trigger(&mut tx, &self.trigger_name)
            .await
            .map_err(|e| {
                RuntimeError::from_msg(format!("Could not load current trigger definition: {e}"))
            })?;

        let row = tx
            .query_one(
                "SELECT count(*) FROM trigger.rule WHERE name = $1",
                &[&self.trigger_name],
            )
            .await
            .map_err(|e| {
                DatabaseError::from_msg(format!("Error checking for rule existance: {e}"))
            })?;

        let count: i64 = row.get(0);

        if count == 0 {
            return Err(Error::Runtime(RuntimeError::from_msg(format!(
                "No trigger found matching name '{}'",
                self.trigger_name
            ))));
        }

        tx.execute("SELECT trigger.delete_rule($1)", &[&self.trigger_name])
            .await
            .map_err(|e| DatabaseError::from_msg(format!("Error deleting rule: {e}")))?;

        tx.commit().await?;

        Ok(Box::new(DeletedTrigger { trigger }))
    }

    fn is_provisioned_change(&self) -> bool {
        false
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type")]
pub struct DeletedTrigger {
    pub trigger: Trigger,
}

impl Display for DeletedTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Removed trigger '{}'", self.trigger.name)
    }
}

#[typetag::serde]
impl Changed for DeletedTrigger {
    fn revert(&self) -> Option<Box<dyn Change>> {
        Some(Box::new(AddTrigger {
            trigger: self.trigger.clone(),
            verify: false,
        }))
    }
}

pub fn load_trigger_from_file(path: &PathBuf) -> Result<Trigger, Error> {
    let f = std::fs::File::open(path).map_err(|e| {
        ConfigurationError::from_msg(format!(
            "Could not open trigger definition file '{}': {}",
            path.display(),
            e
        ))
    })?;

    if path.extension() == Some(std::ffi::OsStr::new("yaml")) {
        let trigger: FileTrigger = serde_yaml::from_reader(f).map_err(|e| {
            RuntimeError::from_msg(format!(
                "Could not read trigger definition from file '{}': {}",
                path.display(),
                e
            ))
        })?;

        Ok(trigger.full_trigger())
    } else if path.extension() == Some(std::ffi::OsStr::new("json")) {
        let trigger: FileTrigger = serde_json::from_reader(f).map_err(|e| {
            RuntimeError::from_msg(format!(
                "Could not read trigger definition from file '{}': {}",
                path.display(),
                e
            ))
        })?;

        Ok(trigger.full_trigger())
    } else {
        Err(ConfigurationError::from_msg(format!(
            "Unsupported trigger definition format '{}'",
            path.extension().unwrap().to_string_lossy()
        ))
        .into())
    }
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type")]
pub struct UpdateTrigger {
    pub trigger: Trigger,
    pub verify: bool,
    pub changes: Option<Vec<String>>,
}

impl UpdateTrigger {
    fn provisioned_changes(&self) -> Vec<String> {
        match &self.changes {
            Some(changes) => {
                let filtered_changes: Vec<String> = changes
                    .iter()
                    .filter(|change| !change.starts_with("change threshold"))
                    .cloned()
                    .collect();
                filtered_changes
            }
            None => Vec::new(),
        }
    }
}

impl fmt::Display for UpdateTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.changes {
            Some(changes) => {
                writeln!(f, "UpdateTrigger({}):", self.trigger.name,)?;

                for change in changes {
                    writeln!(f, " - {}", change)?;
                }

                Ok(())
            }
            None => {
                write!(f, "UpdateTrigger({})", self.trigger)
            }
        }
    }
}

#[async_trait]
#[typetag::serde]
impl Change for UpdateTrigger {
    async fn apply_provisioned(&self, client: &mut Client) -> ChangeResult {
        let mut transaction = client.transaction().await?;

        let existing_trigger = load_trigger(&mut transaction, &self.trigger.name)
            .await
            .map_err(|e| {
                RuntimeError::from_msg(format!("Could not load current trigger definition: {e}"))
            })?;

        // Tear down
        drop_notification_data_function(&self.trigger, &mut transaction).await?;

        unlink_trend_stores(&self.trigger, &mut transaction).await?;

        cleanup_rule(&self.trigger, &mut transaction).await?;

        // Build up

        create_type(&self.trigger, &mut transaction).await?;

        create_kpi_function(&self.trigger, &mut transaction).await?;

        setup_rule(&self.trigger, &mut transaction).await?;

        set_weight(&self.trigger, &mut transaction).await?;

        set_fingerprint_function(&self.trigger, &mut transaction).await?;

        set_condition(&self.trigger, &mut transaction).await?;

        define_notification_message(&self.trigger, &mut transaction).await?;

        define_notification_data(&self.trigger, &mut transaction).await?;

        create_mapping_functions(&self.trigger, &mut transaction).await?;

        link_trend_stores(&self.trigger, &mut transaction).await?;

        set_description(&self.trigger, &mut transaction).await?;

        set_thresholds(&existing_trigger, &mut transaction).await?;

        let check_result = if self.verify {
            Some(run_checks(&self.trigger.name, &mut transaction).await?)
        } else {
            None
        };

        transaction.commit().await?;

        Ok(Box::new(UpdatedTrigger {
            trigger_name: self.trigger.name.clone(),
            check_result,
        }))
    }

    async fn apply(&self, client: &mut Client) -> ChangeResult {
        let mut transaction = client.transaction().await?;
        set_thresholds(&self.trigger, &mut transaction).await?;

        set_enabled(&mut transaction, &self.trigger.name, self.trigger.enabled).await?;

        transaction.commit().await?;

        self.apply_provisioned(client).await
    }

    fn is_provisioned_change(&self) -> bool {
        !self.provisioned_changes().is_empty()
    }

    fn remove_unprovisioned_changes(&mut self) {
        self.changes = Some(self.provisioned_changes());
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type")]
pub struct UpdatedTrigger {
    pub trigger_name: String,
    pub check_result: Option<String>,
}

impl Display for UpdatedTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.check_result {
            Some(result) => {
                write!(f, "Updated trigger '{}': {}", self.trigger_name, result)
            }
            None => {
                write!(f, "Updated trigger '{}'", self.trigger_name)
            }
        }
    }
}

#[typetag::serde]
impl Changed for UpdatedTrigger {
    fn revert(&self) -> Option<Box<dyn Change>> {
        None
    }
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type")]
pub struct UpdateTriggerTags {
    pub trigger_name: String,
    pub old_tags: Vec<String>,
    pub new_tags: Vec<String>,
}

impl fmt::Display for UpdateTriggerTags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UpdateTriggerTags({})", self.trigger_name)
    }
}

#[async_trait]
#[typetag::serde]
impl Change for UpdateTriggerTags {
    async fn apply(&self, client: &mut Client) -> ChangeResult {
        let mut transaction = client.transaction().await?;

        if !trigger_exists(&self.trigger_name, &mut transaction).await? {
            return Err(Error::Runtime(RuntimeError::from_msg(format!(
                "No trigger with name '{}'",
                self.trigger_name
            ))));
        }

        set_tags(&self.trigger_name, &self.new_tags, &mut transaction).await?;

        transaction.commit().await?;

        Ok(Box::new(UpdatedTriggerTags {
            trigger_name: self.trigger_name.clone(),
            old_tags: self.old_tags.clone(),
            new_tags: self.new_tags.clone(),
        }))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type")]
pub struct UpdatedTriggerTags {
    pub trigger_name: String,
    pub old_tags: Vec<String>,
    pub new_tags: Vec<String>,
}

impl Display for UpdatedTriggerTags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Updated trigger tags for trigger '{}'",
            self.trigger_name
        )
    }
}

#[typetag::serde]
impl Changed for UpdatedTriggerTags {
    fn revert(&self) -> Option<Box<dyn Change>> {
        Some(Box::new(UpdateTriggerTags {
            trigger_name: self.trigger_name.clone(),
            old_tags: self.new_tags.clone(),
            new_tags: self.old_tags.clone(),
        }))
    }
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type")]
pub struct RenameTrigger {
    pub trigger: Trigger,
    pub verify: bool,
    pub old_name: String,
}

impl fmt::Display for RenameTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UpdateTrigger({})", self.trigger)
    }
}

#[async_trait]
#[typetag::serde]
impl Change for RenameTrigger {
    async fn apply(&self, client: &mut Client) -> ChangeResult {
        if self.trigger.name.len() > MAX_TRIGGER_NAME_LENGTH {
            return Err(Error::Configuration(ConfigurationError::from_msg(format!(
                "Trigger name too long ({} > {})",
                self.trigger.name.len(),
                MAX_TRIGGER_NAME_LENGTH
            ))));
        }

        let mut transaction = client.transaction().await?;

        if !trigger_exists(&self.old_name, &mut transaction).await? {
            return Err(Error::Runtime(RuntimeError::from_msg(format!(
                "No trigger with name '{}'",
                self.old_name
            ))));
        }

        let mut old_trigger = self.trigger.clone();

        old_trigger.name = self.old_name.clone();

        // Tear down
        drop_notification_data_function(&old_trigger, &mut transaction).await?;

        unlink_trend_stores(&old_trigger, &mut transaction).await?;

        cleanup_rule(&old_trigger, &mut transaction).await?;

        // The actual rename

        rename_trigger(&self.trigger, &self.old_name, &mut transaction).await?;

        // Build up

        create_type(&self.trigger, &mut transaction).await?;

        create_kpi_function(&self.trigger, &mut transaction).await?;

        setup_rule(&self.trigger, &mut transaction).await?;

        set_weight(&self.trigger, &mut transaction).await?;

        set_tags(&self.trigger.name, &self.trigger.tags, &mut transaction).await?;

        set_thresholds(&self.trigger, &mut transaction).await?;

        set_condition(&self.trigger, &mut transaction).await?;

        define_notification_message(&self.trigger, &mut transaction).await?;

        define_notification_data(&self.trigger, &mut transaction).await?;

        create_mapping_functions(&self.trigger, &mut transaction).await?;

        link_trend_stores(&self.trigger, &mut transaction).await?;

        let check_result = if self.verify {
            Some(run_checks(&self.trigger.name, &mut transaction).await?)
        } else {
            None
        };

        transaction.commit().await?;

        Ok(Box::new(RenamedTrigger {
            old_name: self.old_name.clone(),
            new_name: self.trigger.name.clone(),
            check_result,
        }))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type")]
pub struct RenamedTrigger {
    pub old_name: String,
    pub new_name: String,
    pub check_result: Option<String>,
}

impl Display for RenamedTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.check_result {
            Some(result) => {
                write!(
                    f,
                    "Renamed trigger '{}' to '{}': {}",
                    self.old_name, self.new_name, result
                )
            }
            None => {
                write!(
                    f,
                    "Renamed trigger '{}' to '{}'",
                    self.old_name, self.new_name
                )
            }
        }
    }
}

#[typetag::serde]
impl Changed for RenamedTrigger {
    fn revert(&self) -> Option<Box<dyn Change>> {
        None
    }
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type")]
pub struct VerifyTrigger {
    pub trigger_name: String,
}

impl fmt::Display for VerifyTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "VerifyTrigger({})", self.trigger_name)
    }
}

#[async_trait]
#[typetag::serde]
impl Change for VerifyTrigger {
    async fn apply(&self, client: &mut Client) -> ChangeResult {
        let mut transaction = client.transaction().await?;

        let message = run_checks(&self.trigger_name, &mut transaction).await?;

        transaction.commit().await?;

        Ok(Box::new(VerifiedTrigger {
            trigger_name: self.trigger_name.clone(),
            result: message,
        }))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type")]
pub struct VerifiedTrigger {
    pub trigger_name: String,
    pub result: String,
}

impl Display for VerifiedTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.result)
    }
}

#[typetag::serde]
impl Changed for VerifiedTrigger {
    fn revert(&self) -> Option<Box<dyn Change>> {
        None
    }
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type")]
pub struct EnableTrigger {
    pub trigger_name: String,
}

impl fmt::Display for EnableTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EnableTrigger({})", self.trigger_name)
    }
}

#[async_trait]
#[typetag::serde]
impl Change for EnableTrigger {
    async fn apply(&self, client: &mut Client) -> ChangeResult {
        let mut transaction = client.transaction().await?;

        set_enabled(&mut transaction, &self.trigger_name, true).await?;

        transaction.commit().await?;

        Ok(Box::new(EnabledTrigger {
            trigger_name: self.trigger_name.clone(),
        }))
    }

    fn is_provisioned_change(&self) -> bool {
        false
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type")]
pub struct EnabledTrigger {
    pub trigger_name: String,
}

impl Display for EnabledTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Set enabled state of trigger '{}' to 'true'",
            self.trigger_name
        )
    }
}

#[typetag::serde]
impl Changed for EnabledTrigger {
    fn revert(&self) -> Option<Box<dyn Change>> {
        Some(Box::new(DisableTrigger {
            trigger_name: self.trigger_name.clone(),
        }))
    }
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type")]
pub struct DisableTrigger {
    pub trigger_name: String,
}

impl fmt::Display for DisableTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DisableTrigger({})", self.trigger_name)
    }
}

#[async_trait]
#[typetag::serde]
impl Change for DisableTrigger {
    async fn apply(&self, client: &mut Client) -> ChangeResult {
        let mut transaction = client.transaction().await?;

        set_enabled(&mut transaction, &self.trigger_name, false).await?;

        transaction.commit().await?;

        Ok(Box::new(DisabledTrigger {
            trigger_name: self.trigger_name.clone(),
        }))
    }

    fn is_provisioned_change(&self) -> bool {
        false
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type")]
pub struct DisabledTrigger {
    pub trigger_name: String,
}

impl Display for DisabledTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Set enabled state of trigger '{}' to 'false'",
            self.trigger_name
        )
    }
}

#[typetag::serde]
impl Changed for DisabledTrigger {
    fn revert(&self) -> Option<Box<dyn Change>> {
        Some(Box::new(EnableTrigger {
            trigger_name: self.trigger_name.clone(),
        }))
    }
}

fn extract_rule_from_src(src: &str) -> Result<String, TriggerError> {
    let condition_regex = Regex::from_str(r".*\(\$1\) WHERE ((?s).*);[ ]*$").unwrap();

    let captures = condition_regex.captures(src);

    let condition = match captures {
        Some(c) => c.get(1).unwrap().as_str(),
        None => {
            return Err(TriggerError::DatabaseError(DatabaseError::Default(
                format!("Could not extract condition from SQL: '{src}'"),
            )));
        }
    };

    Ok(condition.into())
}

pub async fn load_trigger<T: GenericClient + Send + Sync>(
    conn: &mut T,
    name: &str,
) -> Result<Trigger, TriggerError> {
    let query = concat!(
        "SELECT name, granularity::text, ns::text, rule.description, enabled ",
        "FROM trigger.rule ",
        "LEFT JOIN notification_directory.notification_store ns ON ns.id = notification_store_id ",
        "WHERE name = $1"
    );

    let row = conn
        .query_one(query, &[&String::from(name)])
        .await
        .map_err(|e| TriggerError::NotFound(DatabaseError::from_msg(e.to_string())))?;

    let granularity_str: String = row
        .try_get(1)
        .map_err(|e| TriggerError::DatabaseError(DatabaseError::from_msg(e.to_string())))?;

    let granularity = parse_interval(&granularity_str)
        .map_err(|_| TriggerError::GranularityError(granularity_str))?;

    let notification_store: Option<String> = row
        .try_get(2)
        .map_err(|e| TriggerError::DatabaseError(DatabaseError::from_msg(e.to_string())))?;

    let description: Option<String> = row
        .try_get(3)
        .map_err(|e| TriggerError::DatabaseError(DatabaseError::from_msg(e.to_string())))?;

    let enabled: bool = row.get(4);

    let kpi_data_columns = load_kpi_data_columns(conn, name)
        .await
        .map_err(|e| TriggerError::DatabaseError(DatabaseError::from_msg(e.to_string())))?;

    let kpi_function_source =
        load_function_src(conn, "trigger_rule", &format!("{}_kpi", name)).await?;

    let notification_function_source = load_function_src(
        conn,
        "trigger_rule",
        &format!("{}_notification_message", name),
    )
    .await?;

    let data_function_source =
        load_function_src(conn, "trigger_rule", &format!("{}_notification_data", name)).await?;

    let condition_function_source = load_function_src(conn, "trigger_rule", name).await?;

    let condition = extract_rule_from_src(&condition_function_source)?;

    let weight_function_source =
        load_function_src(conn, "trigger_rule", &format!("{}_weight", name)).await?;

    let thresholds = load_thresholds(conn, name)
        .await
        .map_err(|e| TriggerError::DatabaseError(DatabaseError::from_msg(e.to_string())))?;

    let tags = load_tags(conn, name)
        .await
        .map_err(|e| TriggerError::DatabaseError(DatabaseError::from_msg(e.to_string())))?;

    let fingerprint_function_source =
        load_function_src(conn, "trigger_rule", &format!("{}_fingerprint", name)).await?;

    let trend_store_links = load_trend_store_links(conn, name)
        .await
        .map_err(|e| TriggerError::DatabaseError(DatabaseError::from_msg(e.to_string())))?;

    Ok(Trigger {
        name: String::from(name),
        condition,
        data: data_function_source,
        fingerprint: fingerprint_function_source,
        granularity,
        kpi_data: kpi_data_columns,
        kpi_function: kpi_function_source,
        mapping_functions: Vec::<MappingFunction>::new(),
        notification: notification_function_source,
        notification_store: notification_store.unwrap_or("UNDEFINED".into()),
        tags,
        thresholds,
        trend_store_links,
        weight: weight_function_source,
        description: description.unwrap_or_default(),
        enabled,
    })
}

pub async fn load_triggers<T: GenericClient + Send + Sync>(
    conn: &mut T,
) -> Result<Vec<Trigger>, TriggerError> {
    let mut triggers: Vec<Trigger> = Vec::new();

    let query = "SELECT name FROM trigger.rule";

    let rows = conn.query(query, &[]).await.map_err(|e| {
        TriggerError::DatabaseError(DatabaseError::from_msg(format!(
            "Error loading trend materializations: {e}"
        )))
    })?;

    for row in rows {
        let name = row.get(0);

        let trigger = load_trigger(conn, name).await?;

        triggers.push(trigger);
    }

    Ok(triggers)
}

pub async fn get_notifications<T, Ts>(
    conn: &mut T,
    name: &str,
    timestamp: Ts,
) -> Result<Vec<(i32, String, i32, String, String)>, Error>
where
    T: GenericClient + Send + Sync,
    Ts: ToSql + Send + Sync,
{
    let query = format!(
        "SELECT entity_id, timestamp::text, weight, details, data::text FROM trigger_rule.\"{name}_create_notification\"($1::timestamptz)"
    );

    let query_args = [&timestamp as &(dyn ToSql + Sync)];

    let notifications: Vec<(i32, String, i32, String, String)> = conn
        .query(&query, &query_args)
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error retrieving notifications: {e}")))?
        .into_iter()
        .map(|row| {
            let n1: i32 = row.get(0);
            let n2: String = row.get(1);
            let n3: i32 = row.get(2);
            let n4: String = row.get(3);
            let n5: String = row.get(4);

            (n1, n2, n3, n4, n5)
        })
        .collect();

    Ok(notifications)
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type")]
pub struct CreateNotifications {
    pub trigger_name: String,
    pub timestamp: DateTime<Utc>,
}

impl fmt::Display for CreateNotifications {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CreateNotifications({})", self.trigger_name)
    }
}

#[async_trait]
#[typetag::serde]
impl Change for CreateNotifications
where
    DateTime<Utc>: ToSql,
{
    async fn apply(&self, client: &mut Client) -> ChangeResult {
        let mut transaction = client.transaction().await?;

        let notification_count =
            create_notifications(&mut transaction, &self.trigger_name, self.timestamp).await?;

        transaction.commit().await?;

        Ok(Box::new(CreatedNotifications {
            trigger_name: self.trigger_name.clone(),
            timestamp: self.timestamp,
            notification_count,
        }))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type")]
pub struct CreatedNotifications {
    pub trigger_name: String,
    pub timestamp: DateTime<Utc>,
    pub notification_count: i32,
}

impl Display for CreatedNotifications {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Created {} notifications for trigger '{}'({})",
            self.notification_count, self.trigger_name, self.timestamp
        )
    }
}

#[typetag::serde]
impl Changed for CreatedNotifications {
    fn revert(&self) -> Option<Box<dyn Change>> {
        None
    }
}

pub async fn create_notifications<T>(
    conn: &mut T,
    name: &str,
    timestamp: chrono::DateTime<Utc>,
) -> Result<i32, Error>
where
    T: GenericClient + Send + Sync,
{
    let query = String::from("SELECT trigger.create_notifications($1::name, $2::timestamptz)");

    let row = conn
        .query_one(&query, &[&name, &timestamp])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Error checking for rule existance: {e}")))?;

    let notification_count: i32 = row.try_get(0)?;

    Ok(notification_count)
}

async fn load_kpi_data_columns<T: GenericClient + Send + Sync>(
    conn: &mut T,
    trigger_name: &str,
) -> Result<Vec<KPIDataColumn>, Error> {
    let type_name = format!("{trigger_name}_kpi");

    let query = concat!(
        "select attname, typname ",
        "from pg_class c join pg_attribute a on attrelid = c.oid ",
        "join pg_type t on t.oid = atttypid ",
        "where relname = $1 and attname not in ('timestamp', 'entity_id')"
    );

    let rows = conn
        .query(query, &[&type_name])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Could not load type columns: {e}")))?;

    let kpi_data_columns = rows
        .iter()
        .map(|row| KPIDataColumn {
            name: row.get(0),
            data_type: row.get(1),
        })
        .collect();

    Ok(kpi_data_columns)
}

/// Load the tags linked to a trigger
async fn load_tags<T: GenericClient + Send + Sync>(
    conn: &mut T,
    trigger_name: &str,
) -> Result<Vec<String>, Error> {
    let query = concat!(
        "select tag.name ",
        "from trigger.rule ",
        "join trigger.rule_tag_link rtl on rtl.rule_id = rule.id ",
        "join directory.tag on tag.id = rtl.tag_id ",
        "where rule.name = $1"
    );

    let rows = conn
        .query(query, &[&trigger_name])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Could not load type columns: {e}")))?;

    let tags = rows.iter().map(|row| row.get(0)).collect();

    Ok(tags)
}

async fn load_trend_store_links<T: GenericClient + Send + Sync>(
    conn: &mut T,
    trigger_name: &str,
) -> Result<Vec<TrendStoreLink>, Error> {
    let query = concat!(
        "select tsp.name, timestamp_mapping_func::text ",
        "from trigger.rule ",
        "join trigger.rule_trend_store_link rtsl on rtsl.rule_id = rule.id ",
        "join trend_directory.trend_store_part tsp on tsp.id = rtsl.trend_store_part_id ",
        "where rule.name = $1"
    );

    let rows = conn
        .query(query, &[&trigger_name])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Could not load type columns: {e}")))?;

    let trend_store_links = rows
        .iter()
        .map(|row| TrendStoreLink {
            part_name: row.get(0),
            mapping_function: row.get(1),
        })
        .collect();

    Ok(trend_store_links)
}

async fn load_function_src<T: GenericClient + Send + Sync>(
    conn: &mut T,
    namespace: &str,
    function_name: &str,
) -> Result<String, TriggerError> {
    let query = concat!(
        "select prosrc from pg_proc ",
        "join pg_namespace ns on ns.oid = pronamespace ",
        "where nspname = $1 and proname = $2",
    );

    let row = conn
        .query_one(query, &[&namespace, &function_name])
        .await
        .map_err(|_| TriggerError::FunctionError(function_name.to_string()))?;

    let function_source = row.get(0);

    Ok(function_source)
}

pub async fn load_thresholds<T: GenericClient + Send + Sync>(
    conn: &mut T,
    trigger_name: &str,
) -> Result<Vec<Threshold>, Error> {
    let view_name = format!("{trigger_name}_threshold");

    let query = concat!(
        "select attname, typname ",
        "from pg_class c join pg_attribute a on attrelid = c.oid ",
        "join pg_type t on t.oid = atttypid ",
        "where relname = $1"
    );

    let rows = conn
        .query(query, &[&view_name])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Could not load threshold columns: {e}")))?;

    let values_query = format!(
        "SELECT {} FROM trigger_rule.{}",
        rows.iter()
            .map(|row| format!("{}::text", escape_identifier(row.get(0))))
            .collect::<Vec<String>>()
            .join(","),
        escape_identifier(&view_name),
    );

    let values_row = conn
        .query_one(&values_query, &[])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Could not load threshold columns: {e}")))?;

    let thresholds = rows
        .iter()
        .enumerate()
        .map(|(index, row)| Threshold {
            name: row.get(0),
            data_type: row.get(1),
            value: values_row.get(index),
        })
        .collect();

    Ok(thresholds)
}

pub async fn load_thresholds_with_client(
    conn: &mut Client,
    trigger_name: &str,
) -> Result<Vec<Threshold>, Error> {
    let view_name = format!("{trigger_name}_threshold");

    let query = concat!(
        "select attname, typname ",
        "from pg_class c join pg_attribute a on attrelid = c.oid ",
        "join pg_type t on t.oid = atttypid ",
        "where relname = $1"
    );

    let rows = conn
        .query(query, &[&view_name])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Could not load threshold columns: {e}")))?;

    let values_query = format!(
        "SELECT {} FROM trigger_rule.{}",
        rows.iter()
            .map(|row| format!("{}::text", escape_identifier(row.get(0))))
            .collect::<Vec<String>>()
            .join(","),
        escape_identifier(&view_name),
    );

    let values_row = conn
        .query_one(&values_query, &[])
        .await
        .map_err(|e| DatabaseError::from_msg(format!("Could not load threshold columns: {e}")))?;

    let thresholds = rows
        .iter()
        .enumerate()
        .map(|(index, row)| Threshold {
            name: row.get(0),
            data_type: row.get(1),
            value: values_row.get(index),
        })
        .collect();

    Ok(thresholds)
}

#[must_use]
pub fn dump_trigger(trigger: &Trigger) -> String {
    serde_json::to_string_pretty(trigger).unwrap()
}

#[cfg(test)]
mod tests {
    use super::extract_rule_from_src;

    #[test]
    fn test_rule_extraction_single_line() {
        let condition_function_source = r#" SELECT * FROM trigger_rule."4G/hourly/PacketDropRate_with_threshold"($1) WHERE "packet_drop_rate" > "packet_drop_rate_max"; "#;

        let rule = extract_rule_from_src(condition_function_source).unwrap();

        assert_eq!(rule, r#""packet_drop_rate" > "packet_drop_rate_max""#);
    }

    #[test]
    fn test_rule_extraction_multi_line() {
        let condition_function_source = r#" SELECT * FROM trigger_rule."4G/hourly/PacketDropRate_with_threshold"($1) WHERE "packet_drop_rate" > "packet_drop_rate_max" AND
        "packet_drop_amount" > "packet_drop_amount_min"; "#;

        let rule = extract_rule_from_src(condition_function_source).unwrap();

        assert_eq!(
            rule,
            r#""packet_drop_rate" > "packet_drop_rate_max" AND
        "packet_drop_amount" > "packet_drop_amount_min""#
        );
    }
}
