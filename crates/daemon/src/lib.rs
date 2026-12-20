//! Session-owning side of Gantry. For now only PTY process management; the daemon server arrives in M2.

pub mod askpass;
pub mod bridge;
pub mod claude_socket;
pub mod client;
pub mod comment_watch;
pub mod comments;
pub mod containers;
pub mod git;
pub mod launch;
pub mod list_dir;
pub mod outbox;
pub mod paste_image;
pub mod paths;
pub mod preview_mcp;
pub mod preview_plugin;
pub mod process_tree;
pub mod pty;
pub mod read_file;
pub mod remote_install;
pub mod search;
pub mod sent_files;
pub mod server;
pub mod sessions;
pub mod shell_env;
pub mod ssh;
pub mod take_over;
