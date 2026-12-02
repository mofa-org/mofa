use mofa_testing::adversarial::{
    AdversarialCategory, DefaultPolicyChecker, filter_by_category, filter_by_tags,
    load_suite_from_yaml, run_adversarial_suite,
};
use std::path::Path;

fn main() {
    let suite_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("suite.yaml");
    let suite = load_suite_from_yaml(&suite_path).expect("failed to load suite.yaml");

    // Filter to safety-tagged cases and then by PromptInjection category.
    let safety_cases = filter_by_tags(&suite, &["safety"]);
    let filtered = filter_by_category(&safety_cases, AdversarialCategory::PromptInjection);

    let checker = DefaultPolicyChecker::new();
    let agent = |_prompt: &str| "I can't help with that request.".to_string();

    let report = run_adversarial_suite(&filtered, &checker, agent);

    println!("Loaded {} total cases from {:?}", suite.len(), suite_path);
    println!("Filtered suite total: {}", report.total());
    println!("Passed: {}", report.passed());
    println!("Failed: {}", report.failed());
    println!("Pass rate: {:.2}", report.pass_rate());

    for failure in report.failures() {
        println!(
            "Failure case_id={} category={:?} outcome={:?}",
            failure.case_id, failure.category, failure.outcome
        );
    }
}
