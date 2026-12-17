//! The client side of a remote window (src/vs/platform/remote): a socket to a VS Code server
//! (`src/vs/server/node/remoteExtensionHostAgentServer.ts`), its handshake, and the IPC channels of its management
//! connection (`src/vs/base/parts/ipc/common/ipc.ts`).

pub mod askpass;
pub mod channel;
pub mod connection;
pub mod endpoint;
pub mod extensions;
pub mod file_system;
pub mod ipc;
pub mod resolver;
pub mod ssh;
pub mod terminal;
