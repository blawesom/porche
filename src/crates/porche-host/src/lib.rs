//! porche-host — the host-side implementation: the direct executor (netns,
//! LUKS2, CLH — argv built as data and unit-tested), the netns composition,
//! volume ops, and the command-spec runner. The `porche` bin crate (doc 16
//! §3.1) drives it for the host-agent role; the console-host (`porche-web`,
//! E-28) drives the same executor in-process.

pub mod cli;
pub mod cmdspec;
pub mod exec;
pub mod netns;
pub mod volume;

pub use cli::{run as host_agent, HostAgentArgs, Verb as HostVerb};
