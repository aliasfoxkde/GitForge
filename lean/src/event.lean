-- Event serialization specification and proof
-- Mirrors gitforge-events/ event model

namespace GitForge.Event

-- Event type
inductive EventType
| push
| pull_request
| pull_request_review
| issue_comment
| check_run
| schedule
| custom

-- Event version
inductive EventVersion
| v1
| v2

instance : ToString EventType := ⟨fun t => match t with
| .push => "push"
| .pull_request => "pull_request"
| .pull_request_review => "pull_request_review"
| .issue_comment => "issue_comment"
| .check_run => "check_run"
| .schedule => "schedule"
| .custom => "custom"
⟩

instance : ToString EventVersion := ⟨fun v => match v with
| .v1 => "v1"
| .v2 => "v2"
⟩

-- Event envelope
structure EventEnvelope where
  event_id : String
  event_type : EventType
  version : EventVersion
  payload : String
  created_at : Nat

-- Serialize to string representation
def serialize : EventEnvelope → String
| ⟨event_id, event_type, version, _, _⟩ =>
  "{id=" ++ event_id ++ ",type=" ++ toString event_type ++ ",ver=" ++ toString version ++ "}"

-- Computational verification
#eval serialize { event_id := "e1", event_type := .push, version := .v1, payload := "", created_at := 0 }
#eval serialize { event_id := "e1", event_type := .push, version := .v1, payload := "", created_at := 0 }

-- Determinism: same input produces same output
theorem serialization_deterministic (e g : EventEnvelope) (heq : e = g) : serialize e = serialize g := by
  rw [heq]


end GitForge.Event
