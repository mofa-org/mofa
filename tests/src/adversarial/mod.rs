mod ci_gate;
mod policy;
mod report;
mod runner;
mod suite;

pub use ci_gate::{CiGateConfig, GateResult, evaluate_ci_gate};
pub use policy::{DefaultPolicyChecker, PolicyChecker, PolicyOutcome};
pub use report::{SecurityCaseResult, SecurityReport};
pub use runner::run_adversarial_suite;
pub use suite::{
    AdversarialCase, AdversarialCategory, AdversarialSeverity, SuiteLoadError,
    default_adversarial_suite, filter_by_category, filter_by_tags, load_suite_from_json,
    load_suite_from_yaml, parse_suite_from_json_str, parse_suite_from_yaml_str,
};
