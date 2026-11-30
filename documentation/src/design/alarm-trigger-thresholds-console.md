# 1Optic Alarm Trigger Thresholds

**1Optic Alarm trigger thresholds** is a module of the 1Optic Console. It lets
operators find a notification trigger and change its threshold values, enable
or disable it, create it from a template and see who changed what, without
knowledge of SQL or the admin-service API.

This page describes the module: screens, behaviour, states, texts, design
tokens and the API calls behind each action. Triggers themselves are described
in [Minerva Notification Triggers](./notification_triggers.md).

* Figma: [1optic-alarm-trigger-thresholds](https://www.figma.com/design/UuLSDvMGahAnocEMtEiXbl/1optic-alarm-trigger-thresholds?node-id=1-487&t=GArEb1IG0hTSbgoJ-1)
* Source files: see [Design Files](#design-files)

## Navigation

```mermaid
flowchart LR
    O[Overview] -->|row| T[Trigger page]
    O -->|New trigger| N[New trigger]
    T -->|All triggers| O
    T -->|Delete, confirmed| O
    N -->|Create trigger| O
    N -->|Cancel / All triggers| O
```

Leaving the trigger page or the New trigger page with unsaved input always asks
first (see [Leave with unsaved changes](#leave-with-unsaved-changes) and
[Leave New trigger](#leave-new-trigger)).

## Header

Present on every page:

* **1Optic logo** (colour logo on Night sky; on mobile only the logomark)
* **Module switcher**: button with the current module name (`Trigger
  thresholds`). Opens a list *Modules* with the available Console modules and
  the current one marked; footer text "New modules will appear in this list."
* **Account menu**: avatar with initials. Opens a menu with *Signed in as*
  (user name), *Settings*, *About* and *Sign out*.

## Overview

![Overview](images/alarm-trigger-thresholds/desktop-light-1-overview.png)

A table with all triggers. A row opens the trigger page; rows do not expand and
there is no inline editing.

| Column | Content | Sort |
|---|---|---|
| Trigger | Trigger name | A–Z / Z–A |
| Status | `Enabled` (green dot) / `Disabled` (grey dot) | enabled first / disabled first |
| Thresholds | Number of thresholds: `1 threshold`, `8 thresholds` | most first / fewest first |

* **Default sort**: Status, enabled first.
* **Search** filters on trigger name.
* **Pagination**: 10 triggers per page. Footer shows the range (`11–20 of 28
  triggers`), `Rows per page: 10` and the pager. With one page the footer
  shows the count (`4 triggers`) and the hint "Select a trigger to open its
  page."
* **New trigger** button opens the New trigger page.
* **No results**: "No triggers match “&lt;query&gt;”", "Check the spelling or clear
  the search to see all triggers." and a **Clear search** button. Footer:
  `0 of 4 triggers`.

![No search results](images/alarm-trigger-thresholds/states/no-search-results.png)

## Trigger Page

![Trigger page](images/alarm-trigger-thresholds/desktop-light-2-trigger-page.png)

Title is the trigger name with a back link **← All triggers**. The page has
two cards: *Threshold values* and *Change history*.

### Threshold values

* **Enabled** switch in the top right of the card.
* Threshold inputs in a **four-column grid** (one column on mobile). The label
  is the threshold name.
* Thresholds with a common name pattern are **grouped** under a small heading
  with the pattern and count, e.g. `lte…_ul_interference_avg_max · 6 values`
  (from `lte800_…`, `lte900_…`, … `lte2600_ul_interference_avg_max`).
* **Description** area: out of scope, shown as a dashed placeholder. Keep the
  space so it can be added later.

Input states:

| State | Look |
|---|---|
| Default | Value in the input |
| Focus | Focus ring (UI/Focus) |
| Changed | Value differs from saved: hint `was -106` and a revert icon inside the input; clicking it restores the saved value |
| Error | Red border and message under the input, e.g. `Not a number` |

### Action bar

Bottom of the card: **Delete** on the left; status text, **Discard edits** and
**Save changes** on the right.

| Situation | Status text | Discard / Save |
|---|---|---|
| No edits | `No unsaved changes` | disabled |
| Edits | `1 unsaved change` / `N unsaved changes` | enabled |
| Edits with an invalid value | `Fix 1 value to save` | Save disabled |
| Just saved | `All changes saved` | disabled |

* **Save changes** saves all edits at once. On success: toast **Changes
  saved** and a new row on top of the change history (`Just now`).
* On failure: toast **Could not save. Your edits are kept.** The edited values
  stay in the inputs.
* **Discard edits** restores all saved values.

| Unsaved change | Saved |
|---|---|
| ![](images/alarm-trigger-thresholds/states/unsaved-change.png) | ![](images/alarm-trigger-thresholds/states/saved.png) |

| Invalid value | Save failed |
|---|---|
| ![](images/alarm-trigger-thresholds/states/invalid-value.png) | ![](images/alarm-trigger-thresholds/states/save-failed.png) |

### Delete

**Delete** removes the whole trigger, including its thresholds. It opens a
confirmation dialog:

> **Delete trigger?**
> Delete 4G/1d/HighInterferenceUplink and its thresholds?
> This action cannot be undone.
>
> [Cancel] [Delete trigger]

On confirm: go to the overview with toast **Trigger deleted**.

![Delete confirmation](images/alarm-trigger-thresholds/states/delete-confirmation.png)

### Leave with unsaved changes

Going back (back link, module switcher, browser back) with unsaved edits opens:

> **Discard unsaved changes?**
> Your changes to 4G/1d/HighInterferenceUplink have not been saved.
> If you leave now, they will be lost.
>
> [Keep editing] [Discard changes]

![Leave with unsaved changes](images/alarm-trigger-thresholds/states/leave-unsaved.png)

### Change history

Card under the trigger card: "Who changed what and when."

| Column | Content |
|---|---|
| When | `2026-11-20 09:41`, or `Just now` for a fresh change |
| Action | `Created` (green label) / `Updated` |
| Field | Threshold name, `Status` or `Trigger` |
| Previous | Old value, `—` for Created |
| New | New value; long values are truncated |
| User | Who made the change |

Newest first, with a pager in the footer: 5 rows per page on desktop
(`1–5 of 12 changes`), 3 on mobile (`1–3 of 12`).

## New Trigger

![New trigger](images/alarm-trigger-thresholds/desktop-light-3-new-trigger.png)

| Field | Input | Notes |
|---|---|---|
| Name | Text | Required, error `Enter a name` |
| Enabled | Switch | Off (`Disabled`) by default |
| Template | Select | Required, error `Choose a template` |
| Granularity | Select: `15m`, `1h`, `1day`, `7days`, `1month` | Shown after a template is chosen |
| Weight | Number | Shown after a template is chosen, default `1` |
| Description | — | Rule builder of the template; out of scope, dashed placeholder |

* Before a template is chosen the page shows: "Granularity, weight and the rule
  appear after you choose a template."
* **Create trigger** with missing fields shows the field errors and
  `Fix 2 fields to create`.
* On success: go to the overview with toast **Trigger created**; the new
  trigger is in the list.
* **Cancel** returns to the overview.

![Required fields](images/alarm-trigger-thresholds/states/new-trigger-required-fields.png)

### Leave New trigger

Leaving the page (Cancel, back link, module switcher, browser back) after
something was entered opens:

> **Discard unsaved changes?**
> Your new trigger 4G/1d/NewTrigger has not been created.
> If you leave now, it will be lost.
>
> [Keep editing] [Discard changes]

An empty form is left without asking.

![Leave New trigger](images/alarm-trigger-thresholds/states/new-trigger-leave-unsaved.png)

## Notifications

Short toast at the top centre that disappears by itself.

| Event | Text |
|---|---|
| Saved | Changes saved |
| Save failed | Could not save. Your edits are kept. |
| Deleted | Trigger deleted |
| Created | Trigger created |

## Responsive

Designed at **1440 px** (desktop) and **390 px** (mobile).

On mobile:

* The overview table becomes a list of cards (name, status, number of
  thresholds). Sorting moves to a **Sort** button (`Sort: Status, enabled
  first`) that opens a bottom sheet with the six options: Name A–Z / Z–A,
  Status enabled / disabled first, Thresholds most / fewest first.
* Threshold inputs are in one column.
* Change history rows become cards (when, action, previous → new, field, user).
* **Discard edits** and **Save changes** are fixed at the bottom of the screen;
  the delete button is labelled **Delete trigger** and sits at the bottom of
  the trigger card.
* Change history shows 3 rows per page.
* The Description placeholder is not shown.

| Overview | Trigger page | New trigger |
|---|---|---|
| ![](images/alarm-trigger-thresholds/mobile-light-1-overview.png) | ![](images/alarm-trigger-thresholds/mobile-light-2-trigger-page.png) | ![](images/alarm-trigger-thresholds/mobile-light-3-new-trigger.png) |

## Themes

Every screen exists in a light and a dark theme. In both themes the page
background and header are dark (Night sky with the 1Optic ring graphic); the
theme changes the cards: white cards in light, dark surface cards in dark.

| Overview | Trigger page | New trigger |
|---|---|---|
| ![](images/alarm-trigger-thresholds/desktop-dark-1-overview.png) | ![](images/alarm-trigger-thresholds/desktop-dark-2-trigger-page.png) | ![](images/alarm-trigger-thresholds/desktop-dark-3-new-trigger.png) |

## Design Tokens

From the shared styles of the design file (brand colours from the 1Optic
brandbook).

**Brand colours**

| Token | Value |
|---|---|
| Brand/Night sky | `#0A0E1E` |
| Brand/Deep blue | `#00163E` |
| Brand/Dark blue | `#133461` |
| Brand/Mid blue | `#3669B2` |
| Brand/Sky blue | `#00C3F6` |
| Brand/Bright blue | `#55DFFF` |
| Brand/Geek green | `#00E0BF` |
| Brand/Bright green | `#69FFE6` |
| Brand/White | `#FFFFFF` |

**UI colours (dark theme)**

| Token | Value |
|---|---|
| UI/Text primary | `#F5F7FC` |
| UI/Text secondary | `#ADB9D0` |
| UI/Text subdued | `#8190AD` |
| UI/Surface | `#121B30` |
| UI/Input | `#18243C` |
| UI/Border | `#33435F` |
| UI/Focus | `#55DFFF` |
| UI/Danger | `#FF8193` |
| UI/Danger surface | `#321F2D` |
| UI/Success surface | `#0B3436` |

Light theme values are in the components of the design file.

**Typography**: font **Inter**.

| Style | Weight | Size / line height |
|---|---|---|
| Display | Semi Bold | 32 / 40 |
| Title | Semi Bold | 24 / 32 |
| Heading | Semi Bold | 20 / 28 |
| Body | Regular | 16 / 24 |
| Label | Medium | 14 / 20 |
| Small | Regular | 12 / 16 |

**Components** (page *Components* in the design file): buttons (Primary,
Secondary, Danger; Default, Hover, Focus, Disabled), input (Default, Focus,
Changed, Error, Read only), switch, status label, search, overview row, mobile
overview card, mobile threshold, banners, delete dialog, desktop and mobile
header, icons (arrow, back, check, chevron, close, edit, search, trash).

## API

Trigger endpoints of `admin-service` (`crates/admin-service/trigger.rs`,
`api-spec/openapi.yaml`).

| Action | Endpoint |
|---|---|
| Load overview | `GET /triggers` → `TriggerData[]` |
| Load trigger page | `GET /triggers`, select by name |
| Save thresholds / enabled | `PUT /triggers/{triggerId}` with `TriggerData` |
| Delete | `DELETE /triggers/{triggerId}` |
| Templates for New trigger | `GET /templates`, `GET /templates/{id}` |
| Create trigger | `POST /triggers` with `TemplatedTriggerDefinition` |

`TriggerData` = `name`, `enabled`, `description`, `thresholds[]` (`name`,
`data_type`, `value`). The Thresholds column is the length of `thresholds`.
`value` is a string; validate it against `data_type` before saving (this is
the `Not a number` error).

### Behaviour Based on the API

* **Enabled with Save**: `PUT /triggers/{triggerId}` sends `enabled` together
  with the thresholds, so the **Enabled** switch counts as an unsaved change
  and is saved with **Save changes**.
* **Delete removes the trigger**: `DELETE /triggers/{triggerId}` deletes the
  whole trigger with its thresholds; the dialog, button and toast say so.

### Proposed API Changes

The design proposes these additions to the admin-service API:

1. **Trigger id in the list**: the screens open, update and delete a trigger
   by id (`/triggers/{triggerId}`), so `GET /triggers` returns the id of each
   trigger.
2. **Change history per trigger**: an audit log. Every change writes one row
   per changed field (`timestamp`, `trigger_id`, `user`, `field`, `action`,
   `old_value`, `new_value`) in the same transaction as the change itself;
   creating a trigger writes a `created` row. An endpoint such as
   `GET /triggers/{triggerId}/audit` returns one page of rows, newest first,
   with the total number of rows for the pager.

### Open Question

* **Entity type and template parameters for New trigger**: `POST /triggers`
  requires `entity_type` and `template_instance.parameters`, but the New
  trigger form does not ask for them and `GET /templates/{id}` does not return
  defaults for them (only `id`, `name`, `body` and `sql_body`). They belong to
  the rule builder of the template (see [Out of Scope](#out-of-scope)). Where
  they come from until then is not decided by this design.

## Out of Scope

* **Description**: the rule text of a trigger, the "Show threshold values"
  switch and the rule builder on New trigger are not part of this design. The
  layout keeps a place for them.

## Design Files

All in [`images/alarm-trigger-thresholds/`](images/alarm-trigger-thresholds/):

| File | Content |
|---|---|
| `*.png` | Main screens, desktop and mobile, light and dark |
| `states/*.png` | Desktop states used on this page |
| `svg/*.svg` | Main screens as vectors (text as outlines) |
| `source/1optic-alarm-trigger-thresholds.figcraft` | Source design file (FigCraft), leading. Pages: *Huisstijl* (brand), *Components*, *Screens* (all states in light, dark and mobile) |
| `source/1optic-alarm-trigger-thresholds.fig` | Export of the `.figcraft` file for Figma |
