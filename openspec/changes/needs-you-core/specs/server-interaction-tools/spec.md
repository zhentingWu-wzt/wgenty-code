## MODIFIED Requirements

### Requirement: Interaction resolve endpoint

The daemon SHALL expose `POST /api/v1/interactions/:request_id/resolve` on the protected router to accept a client's answer and unblock the waiting tool. When the original waiter is no longer present (daemon restarted) but the Needs you inbox still holds a `pending` entry for that `request_id`, the endpoint SHALL accept the answer (200), record it as the entry's `resolution`, and surface the answer as the session's next user-input context; it SHALL NOT return 404 for such an entry. Duplicate answers for an already-resolved entry SHALL keep the existing 409 semantics.

#### Scenario: Resolve succeeds

- **WHEN** an authenticated client posts `{ "answer": "..." }` to a pending interaction's resolve endpoint
- **THEN** the waiting `InteractionPort::ask_user_question` future completes with the answer string, and the loop continues

#### Scenario: Resolve unknown or expired

- **WHEN** the request_id has no pending interaction (already resolved, timed out, or never existed) AND the Needs you inbox holds no `pending` entry for it
- **THEN** the endpoint returns 404

#### Scenario: Resolve after daemon restart

- **WHEN** a client posts an answer for a `request_id` whose waiter is gone but whose inbox entry is `pending`
- **THEN** the endpoint returns 200
- **AND** the inbox entry becomes `resolved` with the recorded `resolution`
- **AND** the answer is held as undelivered in the durable inbox and injected as next-user-input context when that session's next turn starts (not via the bounded in-memory message queue)

#### Scenario: Duplicate answer still conflicts

- **WHEN** a client posts a second answer for an already-resolved `request_id`
- **THEN** the endpoint returns 409 with the standing resolution
