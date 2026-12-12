# member-profile Specification

## Purpose
TBD - created by archiving change document-existing-architecture. Update Purpose after archive.
## Requirements
### Requirement: Members manage profile, password, and 2FA

The member portal SHALL provide:
- `GET /portal/profile` — view profile.
- `POST /portal/profile` — update profile fields the member is allowed to change.
- `POST /portal/profile/custom-fields` — update the member's own values for active, member-editable org-defined fields (see the member-custom-fields capability; audited as `update_member_fields`).
- `POST /portal/profile/password` — change password (requires current password).
- `POST /portal/profile/email` — ask to change the email address (requires current password).
- `POST /portal/profile/email/confirm` — confirm the change from the link mailed to the new address.
- `GET /portal/profile/security` — security page (TOTP enrollment, recovery codes).
- `POST /portal/profile/security/totp/enroll/start` — begin TOTP enrollment.
- `POST /portal/profile/security/totp/enroll/confirm` — confirm with code.
- `POST /portal/profile/security/totp/disable` — disable TOTP.
- `POST /portal/profile/security/totp/recovery-codes/regenerate` — regenerate codes.

All routes SHALL require Active/Honorary status via `require_auth_redirect`.

#### Scenario: Profile update accepts only full_name today

- **WHEN** a member submits the profile-update form (`POST /portal/profile`)
- **THEN** the handler SHALL persist only `full_name` via `member_repo.update`; other fields in the body SHALL be ignored. (Org-defined custom fields are saved through the separate `/portal/profile/custom-fields` endpoint, not this form.)

#### Scenario: Profile update is NOT currently audited

- **WHEN** a member updates their full_name from `/portal/profile`
- **THEN** no `audit_logs` row SHALL be written today. (This is a known gap noted as a potential follow-up; the spec captures observed behavior. The custom-fields endpoint, by contrast, audits its saves.)

#### Scenario: Member cannot update admin-only fields

- **WHEN** a member submits a profile update with extra fields in the body (e.g., `is_admin`, `status`)
- **THEN** the handler SHALL ignore them because the construction of `UpdateMemberRequest` populates only `full_name`

### Requirement: Profile update bounds its free-text input

`POST /portal/profile` SHALL validate and length-bound `full_name` before
persisting it, so an authenticated member cannot write unbounded data into
`members.full_name`. The handler SHALL reject the request with an inline error
and SHALL NOT call `member_repo.update` when, checked against the trimmed value,
`full_name` is empty or longer than 200 characters. The trimmed value is what
SHALL be persisted.

This bound matches the one `POST /public/signup` already applies to the same
field (see the `public-signup` capability's requirement that signup bounds and
validates its input fields), so the two entry points that write
`members.full_name` cannot drift apart. The bound matters here because
`full_name` is rendered on the admin member list, on every event and class
roster, in the member CSV export, and in outbound email — surfaces a single
oversized row would degrade for everyone.

#### Scenario: An over-long name is rejected

- **WHEN** a member submits `POST /portal/profile` with a `full_name` longer than
  200 characters
- **THEN** the handler SHALL return its inline error fragment naming the limit,
  and the member's stored `full_name` SHALL be unchanged

#### Scenario: A blank name is rejected

- **WHEN** a member submits `POST /portal/profile` with a `full_name` that is
  empty or whitespace-only
- **THEN** the handler SHALL return its inline error fragment, and the member's
  stored `full_name` SHALL be unchanged

#### Scenario: A valid name is trimmed and saved

- **WHEN** a member submits `POST /portal/profile` with a `full_name` of
  `"  Ada Lovelace  "`
- **THEN** the update SHALL succeed and the stored `full_name` SHALL be exactly
  `"Ada Lovelace"`

### Requirement: A member can change their own email address

A member SHALL be able to move their account to a new email address from the
profile page. `POST /portal/profile/email` SHALL require the member's current
password, drawing on the same per-account step-up budget as a password change,
and SHALL change nothing on the account: it records a request and mails a
single-use link, valid for 24 hours, to the new address. The address SHALL
change only when the member, signed in to the same account, opens that link
(`GET /portal/profile?email_change=<token>`, which shows the change and makes
none) and submits `POST /portal/profile/email/confirm`. Both POSTs SHALL carry a
CSRF token; neither is exempt.

The side-effect chain SHALL be owned by `MemberService`. On a confirmed change
the service SHALL, in one transaction, set the new address, mark it verified,
and retire every unused password-reset token, email-verification token and
email-change request of that member; it SHALL then write a `change_email` audit
entry (old and new address), dispatch `MemberUpdated`, mail a notice to the old
address that does not name the new one, and update the email on the member's Stripe customer when they have
one. A failed Stripe update or notice SHALL be logged and SHALL NOT undo the
change.

#### Scenario: A request does not reveal whether an address is registered

- **WHEN** a member asks to change to an address another account already holds
- **THEN** the response and the profile page's "waiting for confirmation" line SHALL be the same as for an unregistered address, no link SHALL be mailed, and neither account SHALL change

#### Scenario: Opening the link changes nothing

- **WHEN** the mailed link is fetched, any number of times, with or without a session
- **THEN** the address SHALL NOT change; without a session the request is redirected to sign-in and returns to the link afterwards

#### Scenario: A link is bound to the member who asked

- **WHEN** a link issued for one member is opened or confirmed in another member's session
- **THEN** it SHALL be reported as unusable without naming the address it was for, and SHALL remain usable by the member it was issued for

#### Scenario: Only the newest link works

- **WHEN** a member makes a second request before confirming the first
- **THEN** the first link SHALL no longer be usable

#### Scenario: The address was taken in the meantime

- **WHEN** a member confirms a link for an address that another account has since registered
- **THEN** the change SHALL be refused and the member's address SHALL be unchanged

#### Scenario: Requests are bounded

- **WHEN** a member makes more than 5 requests in an hour, or more than 3 links in an hour would go to one address
- **THEN** the sixth request SHALL be refused, and a link beyond the third to one address SHALL NOT be mailed while the response stays the same

#### Scenario: A password change retires a pending request

- **WHEN** the member's password is changed or reset after a request was made and before it was confirmed
- **THEN** the mailed link SHALL no longer be usable, because the request proved a password that is no longer the account's

#### Scenario: Once the change is saved it is not reported as failed

- **WHEN** a step after the address is saved fails (the update event, the notice, the Stripe update)
- **THEN** the failure SHALL be logged and the member SHALL be told the change was made
