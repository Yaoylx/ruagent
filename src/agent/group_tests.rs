//! U1/U2: the grouping prefix rule and the registry's group assignment —
//! pure functions and constructions, no threads, no waiting anywhere.

use super::leading_group_len;
use crate::context::exchange::ToolCall;
use crate::tool::{ConcurrencyGroup, ToolRegistry};

fn r() -> Option<ConcurrencyGroup> {
    Some(ConcurrencyGroup::ReadOnly)
}

fn d() -> Option<ConcurrencyGroup> {
    Some(ConcurrencyGroup::Delegation)
}

fn w() -> Option<ConcurrencyGroup> {
    None
}

/// Applies the prefix rule to a whole response, returning the group sizes.
fn group_sizes(groups: &[Option<ConcurrencyGroup>]) -> Vec<usize> {
    let mut sizes = Vec::new();
    let mut remaining = groups;
    while !remaining.is_empty() {
        let size = leading_group_len(remaining.iter().copied());
        sizes.push(size);
        remaining = &remaining[size..];
    }
    sizes
}

/// U1: the two plan examples verbatim, plus the boundary cases.
#[test]
fn leading_group_len_splits_consecutive_same_groups_with_read_cap() {
    // [R×6, D, D, R, write, R, R, unknown, D] → [R×4] [R×2] [D,D] [R] [write] [R,R] [unknown] [D]
    let input = [
        r(),
        r(),
        r(),
        r(),
        r(),
        r(),
        d(),
        d(),
        r(),
        w(),
        r(),
        r(),
        w(),
        d(),
    ];
    assert_eq!(
        group_sizes(&input),
        vec![4, 2, 2, 1, 1, 2, 1, 1],
        "the plan's first example"
    );
    // Nine consecutive reads → [4] [4] [1].
    let input = [r(); 9];
    assert_eq!(
        group_sizes(&input),
        vec![4, 4, 1],
        "the plan's second example"
    );

    // Empty input: no group at all.
    assert!(group_sizes(&[]).is_empty());
    // A leading group-less call always runs alone, even before reads.
    assert_eq!(group_sizes(&[w(), r()]), vec![1, 1]);
    // A fifth read never joins the first four.
    assert_eq!(leading_group_len([r(), r(), r(), r(), r()]), 4);
    // Delegation has no cap.
    assert_eq!(leading_group_len([d(); 6]), 6);
    // A read before a delegation forms a single-call group.
    assert_eq!(leading_group_len([r(), d()]), 1);
    // An unknown call after a delegation ends the group.
    assert_eq!(group_sizes(&[d(), w()]), vec![1, 1]);
}

fn call(name: &str) -> ToolCall {
    ToolCall {
        id: format!("call-{name}"),
        name: name.to_owned(),
        arguments: "{}".to_owned(),
    }
}

/// U2: the registry's group assignment — the three file tools and the
/// four query names are ReadOnly; writes and unknown tools are alone;
/// the invariant every ReadOnly tool is exactly the Abandonable set.
// The host fixture needs a tokio runtime (its event bus subscribes on
// construction); the test body itself is synchronous — no waiting.
#[tokio::test]
async fn registry_assigns_readonly_to_the_seven_read_tools_only() {
    let fixture = crate::host::test_host_fixture();
    let context = fixture.host.context().clone();
    let service = std::sync::Arc::new(crate::context::query_service::QueryService::new(
        fixture.paths.clone(),
        fixture.host.project().clone(),
    ));
    let memory = crate::memory::MemoryService::new(&fixture.paths, fixture.host.project());
    let workspace = crate::tool::workspace::Workspace::new(&fixture.host.project().root).unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(Box::new(crate::tool::ReadFileTool::new(workspace.clone())));
    registry.register(Box::new(crate::tool::SearchFilesTool::new(
        workspace.clone(),
    )));
    registry.register(Box::new(crate::tool::ListFilesTool::new(workspace.clone())));
    for name in [
        "context_outline",
        "search_context",
        "read_context",
        "read_delivery",
    ] {
        registry.register(Box::new(crate::tool::ContextQueryTool::new(
            name,
            context.clone(),
            service.clone(),
        )));
    }
    registry.register(Box::new(crate::tool::ContextStatusTool::new(
        context.clone(),
    )));
    registry.register(Box::new(crate::tool::CompressContextTool::new(
        context.clone(),
    )));
    registry.register(Box::new(crate::tool::WorkingStateUpdateTool::new(
        context.clone(),
    )));
    registry.register(Box::new(crate::tool::MemoryTool::new(
        memory,
        context.clone(),
        service.clone(),
    )));

    for name in [
        "file_read",
        "search_files",
        "list_files",
        "context_outline",
        "search_context",
        "read_context",
        "read_delivery",
    ] {
        assert_eq!(
            registry.concurrency_group(&call(name)),
            Some(ConcurrencyGroup::ReadOnly),
            "{name} is a read-only group member"
        );
    }
    for name in [
        "context_status",
        "compress_context",
        "working_state_update",
        "memory_write",
        "a_tool_nobody_registered",
    ] {
        assert_eq!(
            registry.concurrency_group(&call(name)),
            None,
            "{name} runs alone"
        );
    }
    // The invariant both directions: group membership and the stop class
    // agree exactly — a read-only member must be abandoneable so a stop
    // can leave it behind, and nothing else may join the group.
    for name in [
        "file_read",
        "search_files",
        "list_files",
        "context_outline",
        "search_context",
        "read_context",
        "read_delivery",
        "context_status",
        "compress_context",
        "working_state_update",
        "memory_write",
    ] {
        let abandonable = registry.stop_class(&call(name)) == crate::tool::StopClass::Abandonable;
        let read_only = registry.concurrency_group(&call(name)) == Some(ConcurrencyGroup::ReadOnly);
        assert_eq!(
            abandonable, read_only,
            "{name}: StopClass::Abandonable exactly iff ConcurrencyGroup::ReadOnly"
        );
    }
}
