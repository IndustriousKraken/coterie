# event-admin-service Specification

## Purpose
TBD - created by archiving change a08-lift-event-admin-orchestration. Update Purpose after archive.
## Requirements
### Requirement: EventAdminService is the single entrypoint for admin-driven event mutations

The system SHALL expose an `EventAdminService` at `src/service/event_admin_service.rs` that owns the full side-effect chain (validation, repo update, audit log, integration dispatch) for every admin-driven event mutation. Admin event handlers SHALL call this service rather than invoking the event repository, audit service, or integration manager directly.

#### Scenario: Handlers call the service, not the repo + collaborators

- **WHEN** an admin POSTs to an event-mutation route (`/portal/admin/events/new`, `/portal/admin/events/:id/update`, `/portal/admin/events/:id/delete`, or any series variant)
- **THEN** the handler SHALL call exactly one `EventAdminService` method to perform the operation; the handler SHALL NOT call `event_repo.{create,update,delete}`, `audit_service.log`, or `integration_manager.handle_event` directly for that flow

#### Scenario: Adding a new admin event action extends the service

- **WHEN** a contributor adds a new admin event mutation
- **THEN** the new method SHALL be added to `EventAdminService` with the audit + integration + (where applicable) integration-event dispatch baked into the method body; handlers calling the method inherit all side-effects

### Requirement: Every mutation method takes an explicit actor_id

`EventAdminService` mutation methods SHALL take `actor_id: Uuid` as a required parameter, passed to `audit_service.log` so audit-row provenance cannot be omitted by the caller.

#### Scenario: Audit row carries actor

- **WHEN** an admin invokes any `EventAdminService` mutation
- **THEN** the resulting `audit_logs` row SHALL have `actor_id = <admin's member uuid>`

### Requirement: EventPublished integration dispatch happens in the service

The service SHALL dispatch `IntegrationEvent::EventPublished` when creating an event whose visibility is not `AdminOnly`. The dispatch SHALL be part of the create method's body; handlers SHALL NOT issue this dispatch separately.

#### Scenario: Members-visible event creation dispatches the event

- **WHEN** an admin creates an event with visibility `MembersOnly` or `Public`
- **THEN** `EventAdminService::create` SHALL emit `IntegrationEvent::EventPublished(event)` via `integration_manager.handle_event(...)` after the persist

#### Scenario: Admin-only event creation does not dispatch

- **WHEN** an admin creates an event with visibility `AdminOnly`
- **THEN** the service SHALL NOT dispatch `EventPublished`; the audit row is still written

### Requirement: Service inherits existing failure semantics

`EventAdminService` SHALL preserve the failure semantics established by `PaymentService` and `MemberService`:

- Audit-log insert failure: logged via `tracing`, swallowed.
- Integration dispatch failure: per-integration failures logged inside `IntegrationManager`; the call returns success.
- Repository failure: propagated as `AppError`.

#### Scenario: Integration dispatch failure does not roll back the event

- **WHEN** `EventAdminService::create` succeeds at the repo insert but Discord rejects the `EventPublished` event
- **THEN** the method SHALL return `Ok(event)`; the integration failure SHALL be logged inside the integration layer

### Requirement: EventAdminService supports per-occurrence exceptions

`EventAdminService` SHALL expose three methods for managing per-occurrence exceptions to a recurring series:

- `cancel_event_occurrence(actor_id, series_id, occurrence_index, reason)` — cancels a single occurrence. Inserts an exception row with `kind = 'cancelled'` and DELETEs the corresponding `events` row. Idempotent.
- `override_event_occurrence(actor_id, series_id, occurrence_index, overrides, reason)` — overrides selected fields on a single occurrence. Inserts an exception row with `kind = 'overridden'` and `override_payload` JSON, then UPDATEs the `events` row with the override values. Returns the updated event.
- `restore_event_occurrence(actor_id, series_id, occurrence_index)` — removes the exception. For cancelled: re-creates the event row from the series template. For overridden: resets the event row to the series template. DELETEs the exception row.

Each method SHALL emit an audit row (`cancel_event_occurrence`, `override_event_occurrence`, `restore_event_occurrence`) per the `audit-logging` capability contract.

#### Scenario: Cancel a single occurrence

- **WHEN** an admin calls `cancel_event_occurrence(admin_id, series_id, 5, Some("holiday"))` on a series whose occurrence 5 currently exists
- **THEN** `event_series_exceptions` SHALL contain a row `(series_id, 5, 'cancelled', NULL, …)`; the `events` row for occurrence 5 SHALL be deleted; an audit row with `action = "cancel_event_occurrence"` SHALL be present

#### Scenario: Override a single occurrence's location

- **WHEN** an admin calls `override_event_occurrence(admin_id, series_id, 7, OccurrenceOverride { location: Some("Conference Room B"), .. })` on a series whose occurrence 7 currently exists
- **THEN** `event_series_exceptions` SHALL contain a row `(series_id, 7, 'overridden', '{"location":"Conference Room B"}', …)`; the `events` row for occurrence 7 SHALL have `location = 'Conference Room B'`; other fields unchanged

#### Scenario: Restore a cancelled occurrence

- **WHEN** an admin calls `restore_event_occurrence(admin_id, series_id, 5)` and occurrence 5 was previously cancelled
- **THEN** the exception row SHALL be deleted; a new `events` row for occurrence 5 SHALL be created from the series template (start_time + template fields recomputed via the recurrence rule)

#### Scenario: Idempotent cancel

- **WHEN** an admin calls `cancel_event_occurrence` twice on the same `(series_id, occurrence_index)` pair
- **THEN** the second call SHALL succeed without error; the exception row remains; the events row remains absent; a second audit row IS emitted

### Requirement: Materializer respects per-occurrence exceptions

The recurring-event materializer (both initial materialization on series creation and the daily horizon-roll) SHALL consult `event_series_exceptions` for each `(series_id, occurrence_index)` pair it would otherwise create:

- If a `cancelled` exception exists → no `events` row is created for that index.
- If an `overridden` exception exists → the `events` row is created from the series template, then the `override_payload`'s non-null fields are applied on top.
- If no exception exists → the `events` row is created from the series template as before.

The materializer SHALL assign `occurrence_index` by the occurrence's **position in the recurrence stream** (counting every stream position, including those that resolve to a `cancelled` exception), consistently across initial materialization and every horizon-roll. Because `cancel_event_occurrence` hard-deletes the cancelled occurrence's `events` row (without lowering `series.materialized_through`), the horizon-roll SHALL NOT infer the next index from a bare aggregate over surviving rows that assumes a survivor sits at its nominal stream position — neither `MAX(occurrence_index)` (a cancelled *trailing* occurrence would shift all later indices down by one and collide a future occurrence with the past cancellation's exception) nor a count anchored on the earliest surviving row treated as index 1 (a cancelled *leading* occurrence would shift the inferred anchor forward and undercount the base index). The horizon-roll SHALL instead derive the base index from a surviving occurrence's own stored `occurrence_index` (its true stream position), keeping numbering aligned regardless of which occurrences were cancelled/deleted.

This guarantees that:
- A cancelled occurrence does NOT reappear on the next horizon-roll.
- An overridden occurrence's overrides do NOT get clobbered when materialization re-runs.
- Cancelling the highest-numbered materialized occurrence does NOT cause the next horizon-roll to skip a real future occurrence or misalign later indices.
- Cancelling the lowest-numbered (first) materialized occurrence does NOT cause the next horizon-roll to undercount the base index or collide a new occurrence with a surviving index.

#### Scenario: Cancelled occurrence stays cancelled across horizon-roll

- **WHEN** an occurrence is cancelled via `cancel_event_occurrence`, then the daily materializer runs (`now + 52 weeks` extends the horizon past the cancelled occurrence's date)
- **THEN** the materializer SHALL NOT recreate an `events` row for that occurrence index; the cancellation persists

#### Scenario: Overridden occurrence overrides survive series re-edit

- **WHEN** occurrence 7 has an `overridden` exception (location = "Room B"), then `update_series` is called with a cutoff before occurrence 7 (forcing re-materialization)
- **THEN** the `events` row for occurrence 7 SHALL be re-created with the series's updated template fields AND the override's location = "Room B" applied on top

#### Scenario: Cancelling the boundary occurrence does not shift later indices

- **WHEN** a series is materialized through occurrence N (the current horizon boundary), an admin cancels occurrence N (deleting its `events` row and leaving `materialized_through` unchanged), and the horizon-roll then materializes further occurrences
- **THEN** the occurrence at stream position N+1 SHALL be created (it SHALL NOT be skipped by colliding with occurrence N's `cancelled` exception), and the newly created rows SHALL carry `occurrence_index = N+1, N+2, …` matching their stream positions

#### Scenario: Cancelling the first occurrence does not shift later indices

- **WHEN** a series is materialized through occurrence N, an admin cancels occurrence 1 (deleting its `events` row so the re-derived `MIN(start_time)` anchor jumps to occurrence 2, and leaving `materialized_through` unchanged), and the horizon-roll then materializes further occurrences
- **THEN** the newly created rows SHALL carry `occurrence_index = N+1, N+2, …` matching their stream positions, and SHALL NOT be shifted down to collide with a surviving occurrence's index

### Requirement: A series keeps the visibility it was created with

The visibility chosen when a series is created applies to every occurrence of it and SHALL NOT be changed afterwards. `update_one` SHALL refuse, with `AppError::BadRequest` and before any write or audit row, an input whose `visibility` differs from the stored visibility of an occurrence that belongs to a series. `update_series_from` SHALL NOT write `visibility` to any occurrence. A standalone event's visibility remains editable.

The admin event form SHALL show the visibility of a series occurrence as a disabled field with a note that it cannot be changed on a recurring event, and SHALL treat the field's absence from the submitted form as "unchanged". An operator who wants a different visibility ends the series and creates a new one.

A series saved by an earlier version MAY hold occurrences with different visibilities. Those are left as they are, and every rule that reads visibility per occurrence continues to apply to them.

#### Scenario: A session's visibility cannot be changed

- **WHEN** `update_one` is called for occurrence 3 of a `MembersOnly` series with `visibility = Public` and a new title
- **THEN** it SHALL return `AppError::BadRequest`, the occurrence SHALL keep its title and visibility, and no `update_event` audit row SHALL be written

#### Scenario: "Edit this and future" leaves visibility alone

- **WHEN** `update_series_from` is called from occurrence 3 with a new title and `visibility = Public` on a `MembersOnly` series
- **THEN** occurrences 3 onward SHALL have the new title and SHALL still be `MembersOnly`

#### Scenario: The form saves a series session without the field

- **WHEN** an admin saves the edit form of a series occurrence, which submits no `visibility` value
- **THEN** the other fields SHALL be saved and the occurrence's visibility SHALL be unchanged

### Requirement: A session copies the nearest earlier session

Wherever this capability says an `events` row is created from, or reset to, "the series template", the template for the occurrence at index N SHALL be the existing occurrence of the same series with the highest `occurrence_index` below N. When no occurrence has a lower index, it SHALL be the one with the lowest index above N. An occurrence that has an `overridden` exception SHALL be passed over while any other occurrence exists, because its row holds the override rather than what the series repeats. This applies to the horizon-roll, to restoring a cancelled occurrence and to resetting an overridden one.

The fields an override cannot set (`event_type`, `visibility`, both prices and whether guests may register) are the exception to passing over an overridden occurrence: they SHALL come from the nearest occurrence by the same rule whether or not it is overridden. Removing an override SHALL leave those fields on the occurrence as they are.

The template SHALL NOT be the first occurrence of the series as such: "edit this and future" rewrites only the occurrences from the edited one on, so the first occurrence does not carry that edit.

#### Scenario: Sessions added after an "edit this and future" carry the edit

- **WHEN** an admin applies "edit this and future" from occurrence 5, changing the title and location, and the horizon-roll later materializes further occurrences
- **THEN** each new occurrence SHALL have the edited title and location, and occurrence 1 SHALL be unchanged

#### Scenario: A restored session matches its neighbours

- **WHEN** occurrences 6 onward were changed by "edit this and future", and occurrences 4 and 8 are each cancelled and then restored
- **THEN** occurrence 4 SHALL be re-created with the fields of occurrence 3, and occurrence 8 with the fields of occurrence 7

#### Scenario: Removing an override does not change who can see the session

- **WHEN** a series saved by an earlier version has occurrences 6 onward set to `AdminOnly` and the earlier ones not, occurrence 6 is given a location override, and the override is then removed
- **THEN** occurrence 6 SHALL still be `AdminOnly`

#### Scenario: A one-off override is not repeated

- **WHEN** the last materialized occurrence has an `overridden` exception and the horizon-roll materializes further occurrences
- **THEN** the new occurrences SHALL NOT carry the overridden values

### Requirement: OccurrenceOverride permits a documented subset of fields

The `OccurrenceOverride` struct SHALL permit overriding the following fields on a per-occurrence basis: `title`, `description`, `start_time`, `end_time`, `location`, `max_attendees`, `rsvp_required`, `image_url`. `null` for a field means "use the series template value."

`event_type` and `visibility` are series-level concerns and SHALL NOT be overridable per-occurrence in this iteration.

#### Scenario: Override with only location set leaves other fields from series

- **WHEN** `override_event_occurrence` is called with `OccurrenceOverride { location: Some("Room B"), .. defaults }` (all other fields `None`)
- **THEN** the resulting `events` row's `location` is "Room B"; `title`, `start_time`, etc. match the series template

### Requirement: EventAdminService surfaces typed errors for invalid inputs

`EventAdminService` mutation methods SHALL return typed `AppError` variants — not panics, not opaque `Internal` errors — for these operator-reachable failure inputs: `update_one` called with a missing `event_id` SHALL return `AppError::NotFound("Event not found")` AND SHALL short-circuit BEFORE writing the audit row (a 404 on the wire MUST NOT produce a phantom `update_event` audit entry); `cancel_event_occurrence`, `override_event_occurrence`, and `restore_event_occurrence` called with `occurrence_index < 1` SHALL return `AppError::BadRequest("occurrence_index must be >= 1")`; and each of those three methods called with a missing `series_id` SHALL return `AppError::NotFound` with a message containing the series id and "not found".

#### Scenario: update_one against missing event_id returns 4xx and writes no audit

- **WHEN** a handler invokes `svc.update_one(actor, missing_event_id, input)` against an `event_id` that does not exist
- **THEN** the method SHALL return `Err(AppError::NotFound(msg))` where `msg.contains("Event not found")`, AND `audit_logs` SHALL contain zero new rows with `action = "update_event"` and `entity_id = missing_event_id`

#### Scenario: Zero-index on occurrence-exception methods returns 4xx

- **WHEN** a handler invokes any of `cancel_event_occurrence(_, _, 0, _)`, `override_event_occurrence(_, _, 0, _, _)`, or `restore_event_occurrence(_, _, 0)`
- **THEN** each method SHALL return `Err(AppError::BadRequest(msg))` where `msg.contains("occurrence_index must be >= 1")`

#### Scenario: Unknown series_id on occurrence-exception methods returns 4xx

- **WHEN** a handler invokes any of the three occurrence-exception methods with a `series_id` that no `event_series` row matches
- **THEN** each method SHALL return `Err(AppError::NotFound(msg))` where `msg.contains("series")` and `msg.contains("not found")`

### Requirement: restore_event_occurrence SHALL audit the no-exception no-op

When `restore_event_occurrence(series_id, occurrence_index)` is invoked against a `(series, index)` pair that has NO `event_series_exceptions` row, the method SHALL return `Ok(None)` (no occurrence resurrection, no events row updated) AND SHALL still write an audit row with `action = "restore_event_occurrence"` and `entity_id = format!("{series_id}#{occurrence_index}")` so the operator's no-op click is still traceable in the audit log.

#### Scenario: Restore with no existing exception still audits

- **WHEN** an admin clicks "Restore" on an occurrence that was never cancelled or overridden (e.g., a UI race or a stale tab)
- **THEN** the service SHALL return `Ok(None)`, AND an `audit_logs` row with `action = "restore_event_occurrence"` and `entity_id = "{series}#{index}"` SHALL be present

