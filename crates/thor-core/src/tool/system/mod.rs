//! The `system` source: the filesystem and the shell.
//!
//! | Tool | Sandbox | Default permission |
//! | --- | --- | --- |
//! | `fs.read`, `fs.glob`, `fs.grep` | none | allow |
//! | `fs.write`, `fs.edit` | writes limited to the working directory and temp dirs | ask |
//! | `shell.sandboxed` | Seatbelt / bubblewrap, writes limited as above | ask |
//! | `shell.user` | none: runs as the user | ask |

pub mod fs;
pub mod shell;

use super::Tool;
use std::sync::Arc;

/// Every system tool.
pub fn tools() -> Vec<Arc<dyn Tool>> {
    let mut v = fs::tools();
    v.extend(shell::tools());
    v
}
