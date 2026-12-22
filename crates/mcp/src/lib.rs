//! Teabloom MCP Server library exports for embedding Streamable HTTP `/mcp`
//! inside unified services such as `teabloom-server` while sharing a single [`teabloom_core::CoreService`].

pub mod params;
pub mod server;

pub use server::TeabloomMcpServer;
