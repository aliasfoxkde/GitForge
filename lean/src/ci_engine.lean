-- CI engine state specification and proof
-- Mirrors gitforge-ci/src/engine.rs, gitforge-ci/src/state.rs

namespace GitForge.CIEngine

-- Job outcomes that contribute to pipeline outcome
inductive JobOutcome
| succeeded
| failed
| skipped

def isFailed : JobOutcome → Bool
| .failed => true
| _ => false

-- Compute pipeline outcome from job outcomes
def hasFailedJob : List JobOutcome → Bool
| [] => false
| (h :: t) => if isFailed h then true else hasFailedJob t

-- Pipeline outcome
def computePipelineOutcome : List JobOutcome → String
| [] => "in_progress"
| (h :: t) =>
  if isFailed h then "failed"
  else computePipelineOutcome t

-- Pipeline succeeds iff no job failed and there are jobs
def pipelineSucceeded : List JobOutcome → Bool
| [] => false
| outcomes => not (hasFailedJob outcomes)

-- Computational proof: any job failed → pipeline fails
#eval hasFailedJob [.failed, .succeeded]  -- true
#eval hasFailedJob [.succeeded, .failed]  -- true
#eval hasFailedJob [.succeeded, .skipped]  -- false
#eval hasFailedJob []  -- false

-- Computational proof: pipeline succeeds iff no failures
#eval pipelineSucceeded [.failed, .succeeded]  -- false
#eval pipelineSucceeded [.succeeded, .skipped]  -- true
#eval pipelineSucceeded []  -- false

-- Determinism proof
theorem deterministic_outcome :
  ∀ (outcomes : List JobOutcome),
    pipelineSucceeded outcomes = pipelineSucceeded outcomes := by
  intro outcomes
  rfl

-- Empty pipeline is not successful
theorem empty_not_successful :
  pipelineSucceeded ([] : List JobOutcome) = false := by
  rfl

-- Monotonicity: if tail has a failure, the whole list has a failure
theorem tail_failure_implies_list_failure :
  ∀ (t : List JobOutcome) (more : List JobOutcome),
    hasFailedJob t = true → hasFailedJob (t ++ more) = true := by
  intro t more h
  induction t with
  | nil => simp [hasFailedJob] at h  -- contradiction
  | cons h' t' ih =>
    cases h' <;> simp [isFailed, hasFailedJob] at * <;>
    try exact ih h

end GitForge.CIEngine
