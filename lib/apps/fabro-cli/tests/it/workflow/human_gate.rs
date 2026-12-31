use fabro_test::TestContext;

use super::{completed_nodes, find_run_dir, agent_fixture, read_conclusion, sandbox_tests, timeout_for};

sandbox_tests!(human_gate, keys = ["ANTHROPIC_API_KEY"]);

fn scenario_human_gate(context: &TestContext, sandbox: &str) {
    context
        .run_cmd()
        .args([
            "--auto-approve",
            "--environment",
            sandbox,
            "--model",
            "claude-haiku-4-5",
        ])
        .arg(agent_fixture(context, sandbox, "human_gate.fabro"))
        .timeout(timeout_for(sandbox))
        .assert()
        .success();

    let run_dir = find_run_dir(context);
    let conclusion = read_conclusion(&run_dir);
    assert_eq!(conclusion["status"].as_str(), Some("succeeded"));

    let nodes = completed_nodes(&run_dir);
    assert!(
        nodes.contains(&"ship".to_string()),
        "ship should be in completed_nodes (auto-approve picks first edge): {nodes:?}"
    );
    assert!(
        !nodes.contains(&"revise".to_string()),
        "revise should NOT be in completed_nodes: {nodes:?}"
    );
}
