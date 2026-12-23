//! MCP tool registry: collects `pub fn tools() -> Vec<(&'static str, Handler)>`
//! from each tool module. Adding a tool module is one line in `all_tools()`.
use crate::rt::mcp::ctx::Handler;

pub fn all_tools() -> Vec<(&'static str, Handler)> {
    let mut tools: Vec<(&'static str, Handler)> = Vec::new();
    tools.extend(crate::rt::mcp::comms::tools());
    tools.extend(crate::rt::mcp::tasks::tools());
    tools.extend(crate::rt::mcp::memory::tools());
    tools.extend(crate::rt::mcp::admin::tools());
    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_registered_tools_without_duplicates() {
        let tools = all_tools();
        let mut names: Vec<&str> = tools.iter().map(|(name, _)| *name).collect();
        names.sort_unstable();
        let len = names.len();
        names.dedup();
        assert_eq!(names.len(), len, "duplicate tool names in registry");
        assert!(names.contains(&"send_message"));
        assert!(names.contains(&"attach_file"));
        assert!(names.contains(&"call_human"));
        assert!(names.contains(&"submit_tasks"));
        assert!(names.contains(&"read_memory_file"));
        assert!(names.contains(&"write_memory_file"));
        assert!(names.contains(&"archive_memory_file"));
        assert!(names.contains(&"report_procedure_outcome"));
        assert!(names.contains(&"report_knowledge_outcome"));
        assert!(names.contains(&"heartbeat_done"));
        assert!(names.contains(&"create_anima"));
        assert!(names.contains(&"grant_workspace_access"));
    }
}
