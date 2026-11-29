use serde_json::Value;
use std::collections::BTreeSet;

pub fn assert_default_tools(tools: &Value) {
    let names: Vec<_> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            tool.as_str()
                .or_else(|| tool["function"]["name"].as_str())
                .unwrap()
        })
        .collect();
    let expected = [
        "read",
        "write",
        "edit",
        "find",
        "grep",
        "exec_command",
        "write_stdin",
        "monitor",
        "sleep",
        "web_fetch",
        "exec",
        "tool_search",
        "call_tool",
    ];
    assert_eq!(names.len(), expected.len());
    assert_eq!(
        names.into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from(expected)
    );
}
