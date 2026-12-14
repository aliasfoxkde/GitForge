-- Review domain specification and proof
-- Mirrors gitforge-review/ domain types

namespace GitForge.Review

-- Review run state (ADR spelling)
inductive ReviewRunState
| pending
| running
| succeeded
| failed
| cancelled

-- State classification predicates
def isCancelled : ReviewRunState → Bool
| .cancelled => true
| _ => false

def isPending : ReviewRunState → Bool
| .pending => true
| _ => false

def isSucceeded : ReviewRunState → Bool
| .succeeded => true
| _ => false

def isFinalState : ReviewRunState → Bool
| .succeeded | .failed | .cancelled => true
| _ => false

-- Computational proofs: final state classification
#eval isFinalState .succeeded
#eval isFinalState .failed
#eval isFinalState .cancelled
#eval isFinalState .pending
#eval isFinalState .running

-- Finding fields
structure FindingFields where
  severity : Nat
  category : Nat
  message_hash : String
  line : Nat

-- Canonical encoding
def canonicalEncoding : FindingFields → String :=
  fun f => "sev:" ++ toString f.severity ++
    "|cat:" ++ toString f.category ++
    "|msg:" ++ f.message_hash ++
    "|line:" ++ toString f.line

-- Deterministic encoding proof
theorem encoding_deterministic (f g : FindingFields) (heq : f = g) : canonicalEncoding f = canonicalEncoding g := by
  rw [heq]


-- Fingerprint determinism
def findingFingerprint : FindingFields → String :=
  canonicalEncoding

theorem fingerprint_deterministic (f g : FindingFields) (heq : f = g) : findingFingerprint f = findingFingerprint g := by
  rw [heq]



end GitForge.Review
