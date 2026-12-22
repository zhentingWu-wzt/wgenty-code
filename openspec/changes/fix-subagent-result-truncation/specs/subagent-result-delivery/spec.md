# subagent-result-delivery Delta Spec

## MODIFIED Requirements

### Requirement: Large subagent results remain accessible without loss
When a subagent produces a result exceeding the persistence threshold, the system SHALL preserve the full content such that the parent agent can access it without lossy truncation. The parent agent SHALL NOT be presented with a fixed-length prefix summary as the only representation of a large result. Truncation at any delivery layer SHALL be explicit (a visible marker) rather than silent, and SHALL be accompanied by a recovery path to the full content.

This requirement applies to every layer a subagent's final reply passes through, including the terminal summary recorded when the child finishes: the summary SHALL be delivered with the same tiered semantics as result content (full inline below the persistence threshold; above it, either full inline plus a disk copy, or a head-prefix summary plus a disk copy). A fixed hard cap (e.g. 500 chars) applied at the terminal-construction layer, with no marker and no recovery path, is a violation.

**Known boundary**: for results between `MAX_INLINE_RESULT_LEN` (4000) and `MAX_FULL_INLINE_LEN` (8000), the terminal summary is full inline with a disk copy and no marker; `sanitize_child_result` still caps the delivered inline summary at 4000 chars. The full content remains recoverable from the disk copy, but this tier carries no inline marker pointing at it. Marker blocks appear only in the `Summarized` tier (>8000). Closing this boundary (changing the sanitize threshold or adding a marker to the `Offloaded` tier) is out of scope for this change.

#### Scenario: Terminal summary no longer hard-truncated at 500 chars
- **WHEN** a subagent completes and its final reply is shorter than `MAX_INLINE_RESULT_LEN` (4000 chars)
- **THEN** the terminal summary delivered to the parent agent SHALL contain the full reply verbatim
- **AND** the summary SHALL NOT be truncated to a 500-character prefix

#### Scenario: Parent agent can recover full content of a large result
- **WHEN** a subagent produces a result larger than `MAX_INLINE_RESULT_LEN` (4000 chars)
- **THEN** the full content SHALL be persisted to disk
- **AND** the parent agent SHALL be able to access the full content (either inline or via a recovery path)

#### Scenario: Large result not replaced by short prefix-only summary
- **WHEN** a subagent result exceeds the persistence threshold
- **THEN** the parent agent SHALL NOT receive only a short prefix summary as the sole representation
- **AND** the full content SHALL remain recoverable
- **AND** when a head-prefix summary is presented, it SHALL carry an explicit truncation marker and the disk path for recovery

#### Scenario: Failed subagent diagnostics are not silently truncated
- **WHEN** a subagent fails and its combined error message (including any partial results) exceeds the legacy 500-char terminal cap
- **THEN** the failure message delivered to the parent agent SHALL follow the same tiered semantics as successful results
- **AND** the parent agent SHALL NOT receive a silently truncated diagnostic that misrepresents the failure

#### Scenario: Persistence failure does not lose content
- **WHEN** disk persistence fails for a large terminal summary
- **THEN** the full summary SHALL still be returned to the parent agent inline (no truncation)
- **AND** the failure SHALL be logged
