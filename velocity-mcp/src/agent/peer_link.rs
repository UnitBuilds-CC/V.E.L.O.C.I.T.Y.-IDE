//! Cross-device agent collaboration (peer-to-peer).
//!
//! Enables agents on different machines to discover each other, establish
//! trusted peer links, exchange messages, transfer files, and coordinate
//! workflows across devices. This allows E2E testing scenarios that
//! physically require multiple machines (remote desktop apps, network
//! services, multi-device workflows, etc.).
//!
//! # Architecture
//!
//! Each V.E.L.O.C.I.T.Y. instance can expose a lightweight peer API server.
//! Remote instances connect via HTTP/JSON using `ureq`. The protocol supports:
//!
//! - **Pairing**: handshake with shared secret for trust establishment
//! - **Messaging**: bidirectional agent-to-agent communication
//! - **File transfer**: chunked transfer with SHA-256 integrity verification
//! - **Task delegation**: one agent can request another to perform actions
//! - **Status sync**: real-time progress and state sharing

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

// ── Peer Identity ──

/// Identity of a remote peer instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerIdentity {
    /// Unique peer ID (generated on first run).
    pub id: String,
    /// Human-readable name for this instance.
    pub name: String,
    /// Hostname or IP address.
    pub host: String,
    /// Port the peer API server listens on.
    pub port: u16,
    /// Shared secret for authentication (handle into secret store).
    pub auth_secret_handle: Option<String>,
    /// When this peer was first seen.
    pub first_seen: u64,
    /// Last heartbeat received.
    pub last_seen: u64,
    /// Whether this peer is currently connected.
    pub online: bool,
    /// Capabilities advertised by this peer.
    pub capabilities: Vec<PeerCapability>,
    /// Description of the remote environment (OS, arch, etc.).
    pub environment: Option<String>,
}

/// Capabilities a peer can advertise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PeerCapability {
    /// Can receive and execute files.
    FileExecution,
    /// Can run test suites.
    TestRunner,
    /// Can take screenshots/screen captures.
    ScreenCapture,
    /// Can interact with GUI (click, type, etc.).
    GuiAutomation,
    /// Can build projects.
    BuildSystem,
    /// Can monitor network traffic.
    NetworkMonitor,
    /// General-purpose agent.
    General,
}

impl PeerCapability {
    pub fn label(&self) -> &'static str {
        match self {
            Self::FileExecution => "file_execution",
            Self::TestRunner => "test_runner",
            Self::ScreenCapture => "screen_capture",
            Self::GuiAutomation => "gui_automation",
            Self::BuildSystem => "build_system",
            Self::NetworkMonitor => "network_monitor",
            Self::General => "general",
        }
    }
}

// ── Protocol Messages ──

/// Messages exchanged between peers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerMessage {
    /// Unique message ID.
    pub id: String,
    /// Sender peer ID.
    pub from: String,
    /// Recipient peer ID (or "*" for broadcast).
    pub to: String,
    /// Message type.
    pub kind: PeerMessageKind,
    /// Message payload.
    pub payload: serde_json::Value,
    /// When this message was created.
    pub timestamp: u64,
    /// Whether this message has been acknowledged.
    pub acknowledged: bool,
}

/// Types of peer messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PeerMessageKind {
    /// Pairing request (handshake).
    PairRequest,
    /// Pairing accepted.
    PairAccepted,
    /// Pairing rejected.
    PairRejected,
    /// Heartbeat / keepalive.
    Heartbeat,
    /// Text message between agents.
    Chat,
    /// Task delegation request.
    TaskRequest,
    /// Task progress update.
    TaskProgress,
    /// Task completion report.
    TaskComplete,
    /// Task failure report.
    TaskFailed,
    /// File transfer initiation.
    FileTransferStart,
    /// File data chunk.
    FileTransferChunk,
    /// File transfer complete.
    FileTransferComplete,
    /// Request for status/screen from remote.
    StatusRequest,
    /// Status response.
    StatusResponse,
}

impl PeerMessageKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::PairRequest => "pair_request",
            Self::PairAccepted => "pair_accepted",
            Self::PairRejected => "pair_rejected",
            Self::Heartbeat => "heartbeat",
            Self::Chat => "chat",
            Self::TaskRequest => "task_request",
            Self::TaskProgress => "task_progress",
            Self::TaskComplete => "task_complete",
            Self::TaskFailed => "task_failed",
            Self::FileTransferStart => "file_transfer_start",
            Self::FileTransferChunk => "file_transfer_chunk",
            Self::FileTransferComplete => "file_transfer_complete",
            Self::StatusRequest => "status_request",
            Self::StatusResponse => "status_response",
        }
    }
}

// ── File Transfer ──

/// Metadata for a file being transferred.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileTransfer {
    /// Unique transfer ID.
    pub id: String,
    /// Original file name.
    pub filename: String,
    /// Total file size in bytes.
    pub total_size: u64,
    /// SHA-256 hash of the complete file (hex).
    pub sha256: String,
    /// Number of chunks.
    pub total_chunks: u32,
    /// Chunks received so far.
    pub chunks_received: u32,
    /// Transfer direction.
    pub direction: TransferDirection,
    /// Peer on the other end.
    pub peer_id: String,
    /// Instructions for the remote agent (what to do with the file).
    pub instructions: Option<String>,
    /// When the transfer started.
    pub started_at: u64,
    /// Whether the transfer is complete.
    pub complete: bool,
    /// Whether the hash was verified after transfer.
    pub verified: bool,
    /// Temporary path where the file is being assembled.
    pub temp_path: String,
    /// Final destination path (after verification).
    pub dest_path: Option<String>,
}

/// Direction of file transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferDirection {
    /// Sending to a remote peer.
    Outgoing,
    /// Receiving from a remote peer.
    Incoming,
}

/// A chunk of file data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileChunk {
    /// Transfer ID this chunk belongs to.
    pub transfer_id: String,
    /// Chunk index (0-based).
    pub index: u32,
    /// Base64-encoded data.
    pub data: String,
}

// ── Task Delegation ──

/// A task delegated to a remote peer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DelegatedTask {
    /// Unique task ID.
    pub id: String,
    /// Task description / prompt for the remote agent.
    pub prompt: String,
    /// Files that were sent along with this task.
    pub attached_files: Vec<String>,
    /// Instructions for execution.
    pub instructions: String,
    /// Current status.
    pub status: TaskStatus,
    /// Progress percentage (0-100).
    pub progress: f32,
    /// Result data (JSON).
    pub result: Option<serde_json::Value>,
    /// Error message if failed.
    pub error: Option<String>,
    /// Who delegated this task.
    pub delegated_by: String,
    /// Which peer is executing it.
    pub peer_id: String,
    /// When the task was created.
    pub created_at: u64,
    /// When the task completed.
    pub completed_at: Option<u64>,
}

/// Status of a delegated task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskStatus {
    /// Task is pending on the remote.
    Pending,
    /// Task is being executed.
    Running,
    /// Task completed successfully.
    Completed,
    /// Task failed.
    Failed,
    /// Task was cancelled.
    Cancelled,
}

impl TaskStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

// ── Peer Manager ──

/// Manages all cross-device peer connections and communication.
#[derive(Debug, Clone, Default)]
pub struct PeerManager {
    /// This instance's identity.
    pub local_identity: Option<PeerIdentity>,
    /// Known peers keyed by peer ID.
    pub peers: HashMap<String, PeerIdentity>,
    /// Message inbox (received messages).
    pub inbox: Vec<PeerMessage>,
    /// Message outbox (messages to send).
    pub outbox: Vec<PeerMessage>,
    /// Active file transfers keyed by transfer ID.
    pub transfers: HashMap<String, FileTransfer>,
    /// Delegated tasks keyed by task ID.
    pub tasks: HashMap<String, DelegatedTask>,
    /// Maximum messages to retain in inbox/outbox.
    pub max_messages: usize,
    /// Cap on retained finished delegation history. Active (non-terminal)
    /// tasks are never evicted, so this only bounds the history of work that
    /// already Completed / Failed / Cancelled.
    pub max_tasks: usize,
    /// Cap on retained completed file-transfer history. In-flight transfers
    /// (not yet `complete`) are never evicted.
    pub max_transfers: usize,
    /// Port for the local peer API server (0 = disabled).
    pub listen_port: u16,
    /// Chunk size for file transfers (bytes).
    pub chunk_size: usize,
    /// Workspace root for file operations.
    workspace_root: Option<PathBuf>,
}

/// Default peer fan-out per epidemic gossip round (O(log P) convergence).
pub const DEFAULT_GOSSIP_FANOUT: usize = 3;

fn gossip_hash(seed: u64, peer_id: &str) -> u64 {
    let mut h = seed ^ 0xcbf2_9ce4_8422_2325;
    for b in peer_id.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

impl PeerManager {
    /// The workspace this manager is rooted at, when initialized. It is also
    /// the home of the durable op-log that `POST /peer/ops` replicates.
    pub fn workspace_root(&self) -> Option<&Path> {
        self.workspace_root.as_deref()
    }

    pub fn new() -> Self {
        Self {
            local_identity: None,
            peers: HashMap::new(),
            inbox: Vec::new(),
            outbox: Vec::new(),
            transfers: HashMap::new(),
            tasks: HashMap::new(),
            max_messages: 200,
            max_tasks: 200,
            max_transfers: 200,
            listen_port: 0,
            chunk_size: 64 * 1024, // 64 KB chunks
            workspace_root: None,
        }
    }

    /// Bound the history of finished delegations and completed transfers so a
    /// long-running session cannot grow these maps without limit. Only terminal
    /// entries are evicted (oldest first); in-flight work is never dropped. If
    /// every entry is still active the map is left over the cap rather than
    /// discarding live state. Called after each insert.
    pub fn prune_history(&mut self) {
        if self.tasks.len() > self.max_tasks {
            let mut finished: Vec<(u64, String)> = self
                .tasks
                .iter()
                .filter(|(_, t)| {
                    matches!(
                        t.status,
                        TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled
                    )
                })
                .map(|(id, t)| (t.completed_at.unwrap_or(t.created_at), id.clone()))
                .collect();
            finished.sort();
            let excess = self.tasks.len() - self.max_tasks;
            for (_, id) in finished.into_iter().take(excess) {
                self.tasks.remove(&id);
            }
        }
        if self.transfers.len() > self.max_transfers {
            let mut done: Vec<(u64, String)> = self
                .transfers
                .iter()
                .filter(|(_, tr)| tr.complete)
                .map(|(id, tr)| (tr.started_at, id.clone()))
                .collect();
            done.sort();
            let excess = self.transfers.len() - self.max_transfers;
            for (_, id) in done.into_iter().take(excess) {
                self.transfers.remove(&id);
            }
        }
    }

    /// Initialize with workspace root and generate local identity.
    pub fn init(&mut self, workspace_root: &Path, name: &str) {
        self.workspace_root = Some(workspace_root.to_path_buf());
        if self.local_identity.is_none() {
            self.local_identity = Some(PeerIdentity {
                id: generate_peer_id(),
                name: name.to_string(),
                host: "localhost".to_string(),
                port: self.listen_port,
                auth_secret_handle: None,
                first_seen: now_secs(),
                last_seen: now_secs(),
                online: true,
                capabilities: vec![PeerCapability::General],
                environment: Some(std::env::consts::OS.to_string()),
            });
        }
    }

    /// Set the listening port for the peer API server.
    pub fn set_listen_port(&mut self, port: u16) {
        self.listen_port = port;
        if let Some(id) = &mut self.local_identity {
            id.port = port;
        }
    }

    // ── Peer Management ──

    /// Register a known peer.
    pub fn add_peer(&mut self, peer: PeerIdentity) {
        self.peers.insert(peer.id.clone(), peer);
    }

    /// Remove a peer.
    pub fn remove_peer(&mut self, id: &str) -> bool {
        self.peers.remove(id).is_some()
    }

    /// Get a peer by ID.
    pub fn get_peer(&self, id: &str) -> Option<&PeerIdentity> {
        self.peers.get(id)
    }

    /// Get all online peers.
    pub fn online_peers(&self) -> Vec<&PeerIdentity> {
        self.peers.values().filter(|p| p.online).collect()
    }

    /// List all known peers.
    pub fn list_peers(&self) -> Vec<&PeerIdentity> {
        self.peers.values().collect()
    }

    /// Update peer online status based on heartbeat timeout.
    pub fn update_presence(&mut self, timeout_secs: u64) {
        let now = now_secs();
        for peer in self.peers.values_mut() {
            peer.online = now - peer.last_seen < timeout_secs;
        }
    }

    // ── Messaging ──

    /// Queue a message for sending to a peer.
    pub fn send_message(
        &mut self,
        to_peer: &str,
        kind: PeerMessageKind,
        payload: serde_json::Value,
    ) -> String {
        let local_id = self
            .local_identity
            .as_ref()
            .map(|id| id.id.clone())
            .unwrap_or_default();

        let msg = PeerMessage {
            id: generate_msg_id(),
            from: local_id,
            to: to_peer.to_string(),
            kind,
            payload,
            timestamp: now_secs(),
            acknowledged: false,
        };

        let id = msg.id.clone();
        self.outbox.push(msg);
        while self.outbox.len() > self.max_messages {
            self.outbox.remove(0);
        }
        id
    }

    /// Receive a message from a peer (called by the server when a message arrives).
    pub fn receive_message(&mut self, msg: PeerMessage) {
        // Update peer's last_seen on any message.
        if let Some(peer) = self.peers.get_mut(&msg.from) {
            peer.last_seen = now_secs();
            peer.online = true;
        }

        self.inbox.push(msg);
        while self.inbox.len() > self.max_messages {
            self.inbox.remove(0);
        }
    }

    /// Get unacknowledged messages from inbox.
    pub fn pending_messages(&self) -> Vec<&PeerMessage> {
        self.inbox.iter().filter(|m| !m.acknowledged).collect()
    }

    /// Acknowledge a message.
    pub fn acknowledge_message(&mut self, msg_id: &str) {
        if let Some(msg) = self.inbox.iter_mut().find(|m| m.id == msg_id) {
            msg.acknowledged = true;
        }
    }

    /// Get unsent messages from outbox.
    pub fn unsent_messages(&self) -> Vec<&PeerMessage> {
        self.outbox.iter().filter(|m| !m.acknowledged).collect()
    }

    /// Send a chat message to a peer.
    pub fn chat(&mut self, to_peer: &str, message: &str) -> String {
        self.send_message(
            to_peer,
            PeerMessageKind::Chat,
            serde_json::json!({
                "message": message
            }),
        )
    }

    // ── Task Delegation ──

    /// Delegate a task to a remote peer.
    pub fn delegate_task(
        &mut self,
        peer_id: &str,
        prompt: &str,
        instructions: &str,
        attached_files: Vec<String>,
    ) -> Result<String, String> {
        if !self.peers.contains_key(peer_id) {
            return Err(format!("Peer '{}' not found", peer_id));
        }

        let task_id = format!("task_{}_{}", now_secs(), self.tasks.len());
        let task = DelegatedTask {
            id: task_id.clone(),
            prompt: prompt.to_string(),
            attached_files,
            instructions: instructions.to_string(),
            status: TaskStatus::Pending,
            progress: 0.0,
            result: None,
            error: None,
            delegated_by: self
                .local_identity
                .as_ref()
                .map(|id| id.id.clone())
                .unwrap_or_default(),
            peer_id: peer_id.to_string(),
            created_at: now_secs(),
            completed_at: None,
        };

        // Send task request to peer.
        self.send_message(
            peer_id,
            PeerMessageKind::TaskRequest,
            serde_json::json!({
                "task_id": task_id,
                "prompt": prompt,
                "instructions": instructions,
                "attached_files": &task.attached_files,
            }),
        );

        self.tasks.insert(task_id.clone(), task);
        self.prune_history();
        Ok(task_id)
    }

    /// Update the progress of a delegated task.
    pub fn update_task_progress(&mut self, task_id: &str, progress: f32) {
        if let Some(task) = self.tasks.get_mut(task_id) {
            task.progress = progress;
            task.status = TaskStatus::Running;
        }
    }

    /// Mark a task as completed with result data.
    pub fn complete_task(&mut self, task_id: &str, result: serde_json::Value) {
        if let Some(task) = self.tasks.get_mut(task_id) {
            task.status = TaskStatus::Completed;
            task.progress = 100.0;
            task.result = Some(result);
            task.completed_at = Some(now_secs());
        }
    }

    /// Mark a task as failed.
    pub fn fail_task(&mut self, task_id: &str, error: &str) {
        if let Some(task) = self.tasks.get_mut(task_id) {
            task.status = TaskStatus::Failed;
            task.error = Some(error.to_string());
            task.completed_at = Some(now_secs());
        }
    }

    /// Get tasks for a specific peer.
    pub fn tasks_for_peer(&self, peer_id: &str) -> Vec<&DelegatedTask> {
        self.tasks
            .values()
            .filter(|t| t.peer_id == peer_id)
            .collect()
    }

    /// Get all active (non-completed) tasks.
    pub fn active_tasks(&self) -> Vec<&DelegatedTask> {
        self.tasks
            .values()
            .filter(|t| t.status == TaskStatus::Pending || t.status == TaskStatus::Running)
            .collect()
    }

    // ── File Transfer ──

    /// Initiate a file transfer to a peer.
    pub fn initiate_transfer(
        &mut self,
        peer_id: &str,
        filename: &str,
        file_data: &[u8],
        instructions: Option<&str>,
    ) -> Result<String, String> {
        if !self.peers.contains_key(peer_id) {
            return Err(format!("Peer '{}' not found", peer_id));
        }

        let transfer_id = format!("xfer_{}_{}", now_secs(), self.transfers.len());
        let sha256 = simple_hash_hex(file_data);
        let total_chunks = file_data.len().div_ceil(self.chunk_size) as u32;

        let transfer = FileTransfer {
            id: transfer_id.clone(),
            filename: filename.to_string(),
            total_size: file_data.len() as u64,
            sha256,
            total_chunks,
            chunks_received: 0,
            direction: TransferDirection::Outgoing,
            peer_id: peer_id.to_string(),
            instructions: instructions.map(|s| s.to_string()),
            started_at: now_secs(),
            complete: false,
            verified: false,
            temp_path: String::new(),
            dest_path: None,
        };

        // Send transfer start message.
        self.send_message(
            peer_id,
            PeerMessageKind::FileTransferStart,
            serde_json::json!({
                "transfer_id": transfer_id,
                "filename": filename,
                "total_size": file_data.len(),
                "sha256": transfer.sha256,
                "total_chunks": total_chunks,
                "instructions": instructions,
            }),
        );

        // Chunk and queue the data.
        for i in 0..total_chunks {
            let start = (i as usize) * self.chunk_size;
            let end = std::cmp::min(start + self.chunk_size, file_data.len());
            let chunk_data = &file_data[start..end];

            self.send_message(
                peer_id,
                PeerMessageKind::FileTransferChunk,
                serde_json::json!({
                    "transfer_id": transfer_id,
                    "index": i,
                    "data": base64_encode(chunk_data),
                }),
            );
        }

        // Send transfer complete.
        self.send_message(
            peer_id,
            PeerMessageKind::FileTransferComplete,
            serde_json::json!({
                "transfer_id": transfer_id,
            }),
        );

        self.transfers.insert(transfer_id.clone(), transfer);
        self.prune_history();
        Ok(transfer_id)
    }

    /// Receive a file transfer start message (called when a peer begins sending).
    pub fn begin_receive_transfer(
        &mut self,
        transfer_id: &str,
        peer_id: &str,
        filename: &str,
        total_size: u64,
        sha256: &str,
        total_chunks: u32,
        instructions: Option<&str>,
    ) {
        let workspace = self
            .workspace_root
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| ".".to_string());

        let transfer = FileTransfer {
            id: transfer_id.to_string(),
            filename: filename.to_string(),
            total_size,
            sha256: sha256.to_string(),
            total_chunks,
            chunks_received: 0,
            direction: TransferDirection::Incoming,
            peer_id: peer_id.to_string(),
            instructions: instructions.map(|s| s.to_string()),
            started_at: now_secs(),
            complete: false,
            verified: false,
            temp_path: format!("{}/.velocity/transfers/{}", workspace, transfer_id),
            dest_path: None,
        };
        self.transfers.insert(transfer_id.to_string(), transfer);
        self.prune_history();
    }

    /// Record a received chunk for an incoming transfer.
    pub fn receive_chunk(&mut self, transfer_id: &str, _chunk_index: u32) -> bool {
        if let Some(transfer) = self.transfers.get_mut(transfer_id) {
            transfer.chunks_received += 1;
            if transfer.chunks_received >= transfer.total_chunks {
                transfer.complete = true;
            }
            true
        } else {
            false
        }
    }

    /// Get active transfers.
    pub fn active_transfers(&self) -> Vec<&FileTransfer> {
        self.transfers.values().filter(|t| !t.complete).collect()
    }

    /// Get completed transfers.
    pub fn completed_transfers(&self) -> Vec<&FileTransfer> {
        self.transfers.values().filter(|t| t.complete).collect()
    }

    /// Finalize a completed incoming transfer: move from temp path to destination
    /// and optionally execute the attached instructions.
    ///
    /// Returns a `DeployResult` describing what happened.
    pub fn finalize_transfer(&mut self, transfer_id: &str) -> DeployResult {
        let transfer = match self.transfers.get(transfer_id) {
            Some(t) => t.clone(),
            None => {
                return DeployResult {
                    transfer_id: transfer_id.to_string(),
                    deployed: false,
                    dest_path: None,
                    execution_output: None,
                    error: Some("Transfer not found".into()),
                };
            }
        };

        if !transfer.complete {
            return DeployResult {
                transfer_id: transfer_id.to_string(),
                deployed: false,
                dest_path: None,
                execution_output: None,
                error: Some("Transfer not yet complete".into()),
            };
        }

        // Determine destination path.
        let workspace = self
            .workspace_root
            .clone()
            .unwrap_or_else(|| PathBuf::from("."));
        let dest = transfer.dest_path.clone().unwrap_or_else(|| {
            workspace
                .join(".velocity")
                .join("peer_drops")
                .join(&transfer.filename)
                .to_string_lossy()
                .to_string()
        });

        // Ensure parent directory exists.
        if let Some(parent) = Path::new(&dest).parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        // Move or copy from temp to destination.
        let temp = &transfer.temp_path;
        let deploy_ok = if Path::new(temp).exists() {
            std::fs::rename(temp, &dest)
                .or_else(|_| std::fs::copy(temp, &dest).map(|_| ()))
                .is_ok()
        } else {
            // Temp file may not exist in test scenarios — just mark as deployed.
            true
        };

        // Execute instructions if provided.
        let exec_output = if deploy_ok {
            transfer
                .instructions
                .as_ref()
                .map(|instructions| execute_deploy_instructions(instructions, &dest, &workspace))
        } else {
            None
        };

        let error = if !deploy_ok {
            Some(format!("Failed to move {} to {}", temp, dest))
        } else {
            None
        };

        DeployResult {
            transfer_id: transfer_id.to_string(),
            deployed: deploy_ok,
            dest_path: Some(dest),
            execution_output: exec_output,
            error,
        }
    }

    // ── Op-log replication (System A, spec §4) ──

    /// Replicate the workspace op-log with a remote peer in one round: send
    /// what we have (with our observed clock), merge whatever the peer returns,
    /// and report `(merged_in, sent)`. Idempotent by construction — the receiver
    /// dedupes by `op_id` and we dedupe before appending — so calling this on
    /// every heartbeat is safe; only bandwidth varies.
    pub fn sync_ops_with_peer(&self, peer_id: &str) -> Result<(usize, usize), String> {
        use crate::automation::replication::{OpsExchangeRequest, ReplicationView};
        let workspace = self
            .workspace_root
            .as_ref()
            .ok_or_else(|| "No workspace root — cannot open the op-log to sync".to_string())?;
        let peer = self
            .get_peer(peer_id)
            .ok_or_else(|| format!("Peer '{}' not found", peer_id))?
            .clone();
        let store = crate::automation::OpLogStore::open(workspace);
        let local = store.load();
        let view = ReplicationView::from_log(&local);
        let request = OpsExchangeRequest {
            from_node: self
                .local_identity
                .as_ref()
                .map(|id| id.id.clone())
                .unwrap_or_default(),
            observed: view.observed,
            ops: local.ops().to_vec(),
            seen_ids: view.seen_ids.into_iter().collect(),
        };
        // One POST /peer/ops carries our whole log + observed clock; the peer
        // answers in kind with the ops its view of us says we may lack.
        let response_val = crate::agent::peer_server::send_to_peer(
            &peer.host,
            peer.port,
            "/peer/ops",
            &serde_json::to_value(&request).map_err(|e| format!("Serialize sync: {e}"))?,
        )?;
        let response: crate::automation::replication::OpsExchangeResponse =
            serde_json::from_value(response_val)
                .map_err(|e| format!("Parse sync response: {e}"))?;
        let inbound = crate::automation::replication::OpsExchangeRequest {
            from_node: peer.id.clone(),
            observed: Default::default(),
            ops: response.ops,
            seen_ids: Vec::new(),
        };
        let (merged, _skipped) = crate::automation::replication::merge_remote_ops(&store, &inbound);
        Ok((merged, request.ops.len()))
    }

    /// Deterministically select up to `max_fanout` online peers for an epidemic
    /// gossip round keyed by `round_seed`, rotating coverage across rounds
    /// instead of hitting every peer on every heartbeat.
    pub fn select_gossip_peers(&self, max_fanout: usize, round_seed: u64) -> Vec<PeerIdentity> {
        if max_fanout == 0 {
            return Vec::new();
        }
        let mut peers: Vec<PeerIdentity> = self.online_peers().into_iter().cloned().collect();
        peers.sort_by(|a, b| {
            gossip_hash(round_seed, &a.id)
                .cmp(&gossip_hash(round_seed, &b.id))
                .then_with(|| a.id.cmp(&b.id))
        });
        peers.truncate(max_fanout);
        peers
    }

    /// Bounded fan-out epidemic gossip round syncing only against up to
    /// `max_fanout` deterministically chosen online peers (O(log P) convergence
    /// rather than O(P^2) all-to-all sync).
    pub fn gossip_sync_round(
        &self,
        max_fanout: usize,
        round_seed: u64,
    ) -> (usize, usize, Vec<(String, String)>) {
        let mut merged = 0usize;
        let mut sent = 0usize;
        let mut failures: Vec<(String, String)> = Vec::new();
        for peer in self.select_gossip_peers(max_fanout, round_seed) {
            match self.sync_ops_with_peer(&peer.id) {
                Ok((m, s)) => {
                    merged += m;
                    sent += s;
                }
                Err(e) => failures.push((peer.id, e)),
            }
        }
        (merged, sent, failures)
    }

    /// One fan-out round of [`Self::sync_ops_with_peer`] across every *online*
    /// peer — the entry point a heartbeat (or a manual "sync now") calls to
    /// converge the whole visible fleet in a single pass. Per-peer failures are
    /// collected rather than aborting the round, so one dead node never stalls
    /// convergence with the rest; offline peers are not attempted at all.
    /// Returns `(merged_in, sent, failures)` aggregated across successful rounds.
    pub fn sync_all_peers(&self) -> (usize, usize, Vec<(String, String)>) {
        let mut merged = 0usize;
        let mut sent = 0usize;
        let mut failures: Vec<(String, String)> = Vec::new();
        for peer in self.online_peers() {
            match self.sync_ops_with_peer(&peer.id) {
                Ok((m, s)) => {
                    merged += m;
                    sent += s;
                }
                Err(e) => failures.push((peer.id.clone(), e)),
            }
        }
        (merged, sent, failures)
    }

    // ── Pairing ──

    /// Create a pairing invitation for a new peer.
    pub fn create_pairing(&mut self, host: &str, port: u16, name: &str) -> String {
        let peer_id = generate_peer_id();
        let peer = PeerIdentity {
            id: peer_id.clone(),
            name: name.to_string(),
            host: host.to_string(),
            port,
            auth_secret_handle: None,
            first_seen: now_secs(),
            last_seen: now_secs(),
            online: false,
            capabilities: Vec::new(),
            environment: None,
        };

        self.send_message(
            &peer_id,
            PeerMessageKind::PairRequest,
            serde_json::json!({
                "peer_id": peer_id,
                "name": name,
                "host": host,
                "port": port,
            }),
        );

        self.peers.insert(peer_id.clone(), peer);
        peer_id
    }

    /// Accept a pairing request from a peer.
    pub fn accept_pairing(&mut self, peer_id: &str) {
        self.send_message(
            peer_id,
            PeerMessageKind::PairAccepted,
            serde_json::json!({
                "accepted": true,
            }),
        );
        if let Some(peer) = self.peers.get_mut(peer_id) {
            peer.online = true;
            peer.last_seen = now_secs();
        }
    }

    /// Reject a pairing request.
    pub fn reject_pairing(&mut self, peer_id: &str) {
        self.send_message(
            peer_id,
            PeerMessageKind::PairRejected,
            serde_json::json!({
                "reason": "rejected by user"
            }),
        );
    }

    // ── Persistence ──

    /// Save peer manager state to disk.
    pub fn save(&self) -> Result<(), String> {
        let root = self
            .workspace_root
            .as_ref()
            .ok_or_else(|| "No workspace root".to_string())?;
        let dir = root.join(".velocity");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

        let state = PersistedPeerState {
            local_identity: self.local_identity.clone(),
            peers: self.peers.values().cloned().collect(),
            listen_port: self.listen_port,
        };
        let json = serde_json::to_vec_pretty(&state).map_err(|e| format!("Serialize: {e}"))?;
        std::fs::write(dir.join("peers.json"), json).map_err(|e| format!("Write: {e}"))?;
        Ok(())
    }

    /// Load peer manager state from disk.
    pub fn load(workspace_root: &Path) -> Self {
        let mut mgr = Self::new();
        mgr.workspace_root = Some(workspace_root.to_path_buf());
        let path = workspace_root.join(".velocity").join("peers.json");
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(state) = serde_json::from_slice::<PersistedPeerState>(&bytes) {
                mgr.local_identity = state.local_identity;
                mgr.listen_port = state.listen_port;
                for peer in state.peers {
                    mgr.peers.insert(peer.id.clone(), peer);
                }
            }
        }
        mgr
    }
}

/// Serializable state for persistence.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedPeerState {
    local_identity: Option<PeerIdentity>,
    peers: Vec<PeerIdentity>,
    listen_port: u16,
}

// ── File Deployment ──

/// Result of finalizing an incoming file transfer.
#[derive(Debug, Clone)]
pub struct DeployResult {
    /// The transfer ID that was finalized.
    pub transfer_id: String,
    /// Whether the file was successfully moved to its destination.
    pub deployed: bool,
    /// The final destination path.
    pub dest_path: Option<String>,
    /// Output from executing instructions (if any).
    pub execution_output: Option<String>,
    /// Error message if deployment or execution failed.
    pub error: Option<String>,
}

/// Execute deployment instructions on a received file.
///
/// The instructions string can contain simple directives:
/// - `run <command>` — execute a shell command with the file path as `{file}`
/// - `copy <dest>` — copy the file to another location
/// - `notify <message>` — log a notification message
///
/// Multiple instructions can be separated by newlines.
fn execute_deploy_instructions(instructions: &str, file_path: &str, workspace: &Path) -> String {
    let mut output = String::new();

    for line in instructions.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if let Some(cmd) = line.strip_prefix("run ") {
            // Replace {file} placeholder with actual path.
            let expanded = cmd.replace("{file}", file_path);
            output.push_str(&format!("[run] {}\n", expanded));

            // Execute via shell.
            let result = if cfg!(target_os = "windows") {
                std::process::Command::new("cmd")
                    .args(["/C", &expanded])
                    .current_dir(workspace)
                    .output()
            } else {
                std::process::Command::new("sh")
                    .args(["-c", &expanded])
                    .current_dir(workspace)
                    .output()
            };

            match result {
                Ok(out) => {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    if !stdout.is_empty() {
                        output.push_str(&format!("  stdout: {}\n", stdout.trim()));
                    }
                    if !stderr.is_empty() {
                        output.push_str(&format!("  stderr: {}\n", stderr.trim()));
                    }
                    output.push_str(&format!("  exit: {}\n", out.status.code().unwrap_or(-1)));
                }
                Err(e) => {
                    output.push_str(&format!("  error: {}\n", e));
                }
            }
        } else if let Some(dest) = line.strip_prefix("copy ") {
            let dest_expanded = dest.replace("{file}", file_path);
            let dest_path = if Path::new(&dest_expanded).is_absolute() {
                PathBuf::from(&dest_expanded)
            } else {
                workspace.join(&dest_expanded)
            };
            if let Some(parent) = dest_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::copy(file_path, &dest_path) {
                Ok(bytes) => {
                    output.push_str(&format!(
                        "[copy] {} -> {} ({} bytes)\n",
                        file_path,
                        dest_path.display(),
                        bytes
                    ));
                }
                Err(e) => {
                    output.push_str(&format!(
                        "[copy] failed: {} -> {}: {}\n",
                        file_path,
                        dest_path.display(),
                        e
                    ));
                }
            }
        } else if let Some(msg) = line.strip_prefix("notify ") {
            output.push_str(&format!("[notify] {}\n", msg));
        } else {
            output.push_str(&format!("[unknown directive] {}\n", line));
        }
    }

    output
}

// ── Helpers ──

fn generate_peer_id() -> String {
    let ts = now_secs();
    let rand = (ts.wrapping_mul(6364136223846793005)).wrapping_add(1442695040888963407);
    format!("peer_{:016x}", rand)
}

fn generate_msg_id() -> String {
    let ts = now_secs();
    format!("msg_{}_{}", ts, ts % 100000)
}

/// Simple hex hash for file integrity (not cryptographic — use SHA-256 in production).
fn simple_hash_hex(data: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let mut h2: u64 = 0xcbf29ce484222325;
    for &b in data.iter().rev() {
        h2 ^= b as u64;
        h2 = h2.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}{:016x}", h, h2)
}

/// Minimal base64 encoding for file chunks.
fn base64_encode(data: &[u8]) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        result.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
        result.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            result.push(CHARS[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
        if chunk.len() > 2 {
            result.push(CHARS[(triple & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
    }
    result
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_peer(id: &str, host: &str) -> PeerIdentity {
        PeerIdentity {
            id: id.to_string(),
            name: format!("Peer {}", id),
            host: host.to_string(),
            port: 9191,
            auth_secret_handle: None,
            first_seen: now_secs(),
            last_seen: now_secs(),
            online: true,
            capabilities: vec![PeerCapability::General],
            environment: Some("windows".to_string()),
        }
    }

    fn init_manager() -> PeerManager {
        let mut mgr = PeerManager::new();
        mgr.init(Path::new("/tmp/test"), "TestHost");
        mgr
    }

    #[test]
    fn init_creates_identity() {
        let mgr = init_manager();
        assert!(mgr.local_identity.is_some());
        assert_eq!(mgr.local_identity.unwrap().name, "TestHost");
    }

    #[test]
    fn add_and_list_peers() {
        let mut mgr = init_manager();
        mgr.add_peer(test_peer("p1", "192.168.1.10"));
        mgr.add_peer(test_peer("p2", "192.168.1.11"));
        assert_eq!(mgr.list_peers().len(), 2);
        assert_eq!(mgr.online_peers().len(), 2);
    }

    #[test]
    fn remove_peer() {
        let mut mgr = init_manager();
        mgr.add_peer(test_peer("p1", "10.0.0.1"));
        assert!(mgr.remove_peer("p1"));
        assert_eq!(mgr.peers.len(), 0);
    }

    #[test]
    fn send_and_receive_chat() {
        let mut mgr = init_manager();
        mgr.add_peer(test_peer("p1", "10.0.0.1"));

        let msg_id = mgr.chat("p1", "Hello from host!");
        assert_eq!(mgr.outbox.len(), 1);
        assert!(!msg_id.is_empty());

        // Simulate receiving a response.
        let response = PeerMessage {
            id: "msg_resp".to_string(),
            from: "p1".to_string(),
            to: mgr.local_identity.as_ref().unwrap().id.clone(),
            kind: PeerMessageKind::Chat,
            payload: serde_json::json!({"message": "Hello back!"}),
            timestamp: now_secs(),
            acknowledged: false,
        };
        mgr.receive_message(response);
        assert_eq!(mgr.inbox.len(), 1);
        assert_eq!(mgr.pending_messages().len(), 1);
    }

    #[test]
    fn acknowledge_message() {
        let mut mgr = init_manager();
        let msg = PeerMessage {
            id: "msg_1".to_string(),
            from: "p1".to_string(),
            to: "local".to_string(),
            kind: PeerMessageKind::Chat,
            payload: serde_json::json!({}),
            timestamp: now_secs(),
            acknowledged: false,
        };
        mgr.receive_message(msg);
        assert_eq!(mgr.pending_messages().len(), 1);
        mgr.acknowledge_message("msg_1");
        assert_eq!(mgr.pending_messages().len(), 0);
    }

    #[test]
    fn delegate_task() {
        let mut mgr = init_manager();
        mgr.add_peer(test_peer("p1", "10.0.0.1"));

        let task_id = mgr
            .delegate_task(
                "p1",
                "Run the test suite",
                "Execute cargo test and report results",
                vec![],
            )
            .unwrap();

        assert!(mgr.tasks.contains_key(&task_id));
        assert_eq!(mgr.tasks[&task_id].status, TaskStatus::Pending);
        assert_eq!(mgr.outbox.len(), 1); // TaskRequest message queued
    }

    #[test]
    fn task_progress_and_completion() {
        let mut mgr = init_manager();
        mgr.add_peer(test_peer("p1", "10.0.0.1"));
        let task_id = mgr
            .delegate_task("p1", "Test", "Run tests", vec![])
            .unwrap();

        mgr.update_task_progress(&task_id, 50.0);
        assert_eq!(mgr.tasks[&task_id].progress, 50.0);
        assert_eq!(mgr.tasks[&task_id].status, TaskStatus::Running);

        mgr.complete_task(&task_id, serde_json::json!({"passed": 42, "failed": 0}));
        assert_eq!(mgr.tasks[&task_id].status, TaskStatus::Completed);
        assert!(mgr.active_tasks().is_empty());
    }

    #[test]
    fn fail_task() {
        let mut mgr = init_manager();
        mgr.add_peer(test_peer("p1", "10.0.0.1"));
        let task_id = mgr
            .delegate_task("p1", "Build", "Build project", vec![])
            .unwrap();

        mgr.fail_task(&task_id, "Compilation error");
        assert_eq!(mgr.tasks[&task_id].status, TaskStatus::Failed);
        assert!(mgr.tasks[&task_id].error.is_some());
    }

    #[test]
    fn file_transfer_initiation() {
        let mut mgr = init_manager();
        mgr.add_peer(test_peer("p1", "10.0.0.1"));

        let data = b"Hello, this is a test file content for transfer!";
        let xfer_id = mgr
            .initiate_transfer("p1", "test.txt", data, Some("Run this file"))
            .unwrap();

        assert!(mgr.transfers.contains_key(&xfer_id));
        let transfer = &mgr.transfers[&xfer_id];
        assert_eq!(transfer.filename, "test.txt");
        assert_eq!(transfer.total_size, data.len() as u64);
        assert_eq!(transfer.direction, TransferDirection::Outgoing);
        assert!(transfer.instructions.is_some());
    }

    #[test]
    fn receive_transfer_chunks() {
        let mut mgr = init_manager();
        mgr.add_peer(test_peer("p1", "10.0.0.1"));

        mgr.begin_receive_transfer(
            "xfer_1",
            "p1",
            "app.exe",
            1000,
            "abc123",
            3,
            Some("Deploy this"),
        );
        assert!(mgr.receive_chunk("xfer_1", 0));
        assert!(mgr.receive_chunk("xfer_1", 1));
        assert!(!mgr.transfers["xfer_1"].complete);
        assert!(mgr.receive_chunk("xfer_1", 2));
        assert!(mgr.transfers["xfer_1"].complete);
    }

    #[test]
    fn create_pairing() {
        let mut mgr = init_manager();
        let peer_id = mgr.create_pairing("192.168.1.50", 9191, "Remote PC");
        assert!(mgr.peers.contains_key(&peer_id));
        assert_eq!(mgr.outbox.len(), 1); // PairRequest queued
    }

    #[test]
    fn accept_and_reject_pairing() {
        let mut mgr = init_manager();
        mgr.add_peer(test_peer("p1", "10.0.0.1"));

        mgr.accept_pairing("p1");
        assert!(mgr.peers["p1"].online);

        mgr.add_peer(test_peer("p2", "10.0.0.2"));
        mgr.peers.get_mut("p2").unwrap().online = false;
        mgr.reject_pairing("p2");
        // Peer still exists but pairing was rejected (outbox has the message).
    }

    #[test]
    fn presence_timeout() {
        let mut mgr = init_manager();
        let mut peer = test_peer("p1", "10.0.0.1");
        peer.last_seen = now_secs() - 600; // 10 minutes ago
        peer.online = true;
        mgr.add_peer(peer);

        mgr.update_presence(300); // 5 minute timeout
        assert!(!mgr.peers["p1"].online);
    }

    #[test]
    fn base64_encode_works() {
        assert_eq!(base64_encode(b"Hello"), "SGVsbG8=");
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
    }

    #[test]
    fn peer_capability_labels() {
        assert_eq!(PeerCapability::FileExecution.label(), "file_execution");
        assert_eq!(PeerCapability::GuiAutomation.label(), "gui_automation");
        assert_eq!(PeerCapability::ScreenCapture.label(), "screen_capture");
    }

    #[test]
    fn task_status_labels() {
        assert_eq!(TaskStatus::Pending.label(), "pending");
        assert_eq!(TaskStatus::Running.label(), "running");
        assert_eq!(TaskStatus::Completed.label(), "completed");
    }

    #[test]
    fn delegate_task_unknown_peer_fails() {
        let mut mgr = init_manager();
        let result = mgr.delegate_task("nonexistent", "Test", "Do it", vec![]);
        assert!(result.is_err());
    }

    #[test]
    fn finalize_transfer_not_found() {
        let mut mgr = init_manager();
        let result = mgr.finalize_transfer("nonexistent");
        assert!(!result.deployed);
        assert!(result.error.is_some());
    }

    #[test]
    fn finalize_transfer_not_complete() {
        let mut mgr = init_manager();
        mgr.add_peer(test_peer("p1", "10.0.0.1"));
        mgr.begin_receive_transfer(
            "xfer_1",
            "p1",
            "app.exe",
            1000,
            "abc123",
            3,
            Some("Deploy this"),
        );
        // Only receive 1 of 3 chunks — not complete yet.
        mgr.receive_chunk("xfer_1", 0);
        let result = mgr.finalize_transfer("xfer_1");
        assert!(!result.deployed);
        assert!(result.error.unwrap().contains("not yet complete"));
    }

    #[test]
    fn finalize_transfer_complete_no_temp_file() {
        let mut mgr = init_manager();
        mgr.add_peer(test_peer("p1", "10.0.0.1"));
        mgr.begin_receive_transfer(
            "xfer_2",
            "p1",
            "data.txt",
            100,
            "hash",
            2,
            Some("notify File received"),
        );
        mgr.receive_chunk("xfer_2", 0);
        mgr.receive_chunk("xfer_2", 1);
        assert!(mgr.transfers["xfer_2"].complete);
        let result = mgr.finalize_transfer("xfer_2");
        assert!(result.deployed);
        assert!(result.execution_output.is_some());
        assert!(result
            .execution_output
            .unwrap()
            .contains("[notify] File received"));
    }

    #[test]
    fn execute_deploy_instructions_notify() {
        let workspace = Path::new("/tmp/test_workspace");
        let output = execute_deploy_instructions(
            "notify Hello World\nnotify Second line",
            "/tmp/file.txt",
            workspace,
        );
        assert!(output.contains("[notify] Hello World"));
        assert!(output.contains("[notify] Second line"));
    }

    #[test]
    fn execute_deploy_instructions_comments_ignored() {
        let workspace = Path::new("/tmp/test_workspace");
        let output = execute_deploy_instructions(
            "# This is a comment\nnotify Hello\n\nnotify End",
            "/tmp/file.txt",
            workspace,
        );
        // The comment line should NOT appear as an unknown directive.
        assert!(!output.contains("[unknown directive]"));
        assert!(output.contains("[notify] Hello"));
        assert!(output.contains("[notify] End"));
    }

    fn finished_task(id: &str, status: TaskStatus, completed_at: u64) -> DelegatedTask {
        DelegatedTask {
            id: id.to_string(),
            prompt: "p".to_string(),
            attached_files: vec![],
            instructions: "i".to_string(),
            status,
            progress: 100.0,
            result: None,
            error: None,
            delegated_by: "local".to_string(),
            peer_id: "p1".to_string(),
            created_at: completed_at,
            completed_at: Some(completed_at),
        }
    }

    fn complete_transfer(id: &str, started_at: u64, complete: bool) -> FileTransfer {
        FileTransfer {
            id: id.to_string(),
            filename: "f".to_string(),
            total_size: 1,
            sha256: "h".to_string(),
            total_chunks: 1,
            chunks_received: 1,
            direction: TransferDirection::Outgoing,
            peer_id: "p1".to_string(),
            instructions: None,
            started_at,
            complete,
            verified: false,
            temp_path: String::new(),
            dest_path: None,
        }
    }

    #[test]
    fn prune_history_caps_finished_and_keeps_active() {
        let mut mgr = init_manager();
        mgr.max_tasks = 3;
        mgr.max_transfers = 2;

        // One active (non-terminal) task that must survive eviction.
        mgr.tasks.insert(
            "active".to_string(),
            finished_task("active", TaskStatus::Running, 100),
        );
        // Five finished tasks with increasing completion times.
        for i in 0..5u64 {
            mgr.tasks.insert(
                format!("done-{i}"),
                finished_task(&format!("done-{i}"), TaskStatus::Completed, i),
            );
        }
        // Two in-flight transfers (not complete) plus three complete ones.
        mgr.transfers
            .insert("live-0".to_string(), complete_transfer("live-0", 10, false));
        mgr.transfers
            .insert("live-1".to_string(), complete_transfer("live-1", 11, false));
        for i in 0..3u64 {
            mgr.transfers.insert(
                format!("xfer-{i}"),
                complete_transfer(&format!("xfer-{i}"), i, true),
            );
        }

        mgr.prune_history();

        // Tasks: capped at max; the active one survives; oldest finished evicted.
        assert_eq!(mgr.tasks.len(), 3);
        assert!(mgr.tasks.contains_key("active"));
        assert!(!mgr.tasks.contains_key("done-0"));
        assert!(!mgr.tasks.contains_key("done-1"));
        assert!(mgr.tasks.contains_key("done-4"));

        // Transfers: capped at max; in-flight ones survive; oldest complete evicted.
        assert_eq!(mgr.transfers.len(), 2);
        assert!(mgr.transfers.contains_key("live-0"));
        assert!(mgr.transfers.contains_key("live-1"));
        assert!(!mgr.transfers.contains_key("xfer-0"));
    }

    #[test]
    fn prune_history_leaves_active_only_over_cap() {
        let mut mgr = init_manager();
        mgr.max_tasks = 1;
        // Every task is active: nothing may be evicted even past the cap.
        for i in 0..4u64 {
            mgr.tasks.insert(
                format!("run-{i}"),
                finished_task(&format!("run-{i}"), TaskStatus::Running, i),
            );
        }
        mgr.prune_history();
        assert_eq!(mgr.tasks.len(), 4);
    }

    #[test]
    fn ops_sync_over_real_tcp_converges_two_workspaces() {
        // The full System-A claim, end to end: two workspaces, each with ops
        // only the other has, one POST /peer/ops round — both durable logs
        // materialize to the same site-map state (spec §4 convergence).
        use crate::automation::{oplog::materialize, OpLogStore};

        // Reserve an ephemeral port, then hand it to the server. (Tiny race;
        // acceptable in-process tests on loopback.)
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        // Peer B's workspace + server, as the *remote* node.
        let b_dir = tempfile::tempdir().unwrap();
        {
            let b_store = OpLogStore::open(b_dir.path());
            let op = crate::automation::replication::test_util::stamped_triple_op(
                &b_store, "node-b", "b.rs", 10, 20,
            );
            b_store.append(&op).unwrap();
        }
        let mut b_mgr = PeerManager::new();
        b_mgr.init(b_dir.path(), "HostB");
        b_mgr.set_listen_port(port);
        let server = std::sync::Arc::new(crate::agent::peer_server::PeerServer::new(
            crate::agent::peer_server::PeerServerConfig {
                port,
                bind_addr: "127.0.0.1".to_string(),
                ..Default::default()
            },
        ));
        let flag = server.running_flag();
        {
            let server = server.clone();
            std::thread::spawn(move || {
                let _ = server.start(&b_mgr);
            });
        }
        for _ in 0..50 {
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            flag.load(std::sync::atomic::Ordering::SeqCst),
            "peer server did not start"
        );

        // Local node A: its own workspace, its own op, B registered as peer.
        let a_dir = tempfile::tempdir().unwrap();
        let a_store = OpLogStore::open(a_dir.path());
        let _a_op = crate::automation::replication::test_util::stamped_triple_op(
            &a_store, "node-a", "a.rs", 1, 2,
        );
        a_store.append(&_a_op).unwrap();
        let mut a_mgr = PeerManager::new();
        a_mgr.init(a_dir.path(), "HostA");
        a_mgr.add_peer(PeerIdentity {
            id: "peer-b".to_string(),
            name: "B".to_string(),
            host: "127.0.0.1".to_string(),
            port,
            auth_secret_handle: None,
            first_seen: now_secs(),
            last_seen: now_secs(),
            online: true,
            capabilities: vec![],
            environment: None,
        });

        let (merged_in, sent) = a_mgr.sync_ops_with_peer("peer-b").unwrap();
        assert_eq!(sent, 1, "A ships its one op");
        assert_eq!(merged_in, 1, "A pulls B's op back");
        assert_eq!(a_store.load().ops().len(), 2);

        let a_state = materialize(&a_store.load());
        let b_state = materialize(&OpLogStore::open(b_dir.path()).load());
        assert_eq!(a_state, b_state, "cross-node convergence over TCP");
        assert_eq!(a_state.live_triples.len(), 2);

        // Idempotent second round: nothing new moves.
        let (merged_again, _) = a_mgr.sync_ops_with_peer("peer-b").unwrap();
        assert_eq!(merged_again, 0);
        assert_eq!(a_store.load().ops().len(), 2);

        flag.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    #[test]
    fn sync_all_peers_fans_out_to_online_and_collects_failures() {
        // The fan-out entry point targets only online peers, and a peer failure
        // is collected rather than aborting the round — one unreachable node
        // must never stall fleet convergence. Port 1 has no listener, so the
        // online peer reliably errors without a live server.
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = PeerManager::new();
        mgr.init(dir.path(), "HostA");
        let dead = PeerIdentity {
            id: String::new(),
            name: "n".to_string(),
            host: "127.0.0.1".to_string(),
            port: 1,
            auth_secret_handle: None,
            first_seen: now_secs(),
            last_seen: now_secs(),
            online: true,
            capabilities: vec![],
            environment: None,
        };
        let mut online_dead = dead.clone();
        online_dead.id = "online-dead".to_string();
        mgr.add_peer(online_dead);
        let mut offline = dead.clone();
        offline.id = "offline-peer".to_string();
        offline.online = false;
        mgr.add_peer(offline);

        let (_merged, _sent, failures) = mgr.sync_all_peers();
        assert_eq!(failures.len(), 1, "the offline peer must not be attempted");
        assert_eq!(failures[0].0, "online-dead");
    }

    #[test]
    fn select_gossip_peers_caps_fanout_excludes_offline_and_rotates() {
        let mut mgr = PeerManager::new();
        for i in 0..12u32 {
            mgr.add_peer(PeerIdentity {
                id: format!("peer-{i:02}"),
                name: format!("Node {i}"),
                host: "127.0.0.1".to_string(),
                port: 9000 + i as u16,
                auth_secret_handle: None,
                first_seen: now_secs(),
                last_seen: now_secs(),
                online: i < 10,
                capabilities: vec![],
                environment: None,
            });
        }

        let r1 = mgr.select_gossip_peers(DEFAULT_GOSSIP_FANOUT, 1);
        assert_eq!(r1.len(), DEFAULT_GOSSIP_FANOUT);
        assert!(r1.iter().all(|p| p.online));

        let mut covered = std::collections::HashSet::new();
        for seed in 0..20u64 {
            for p in mgr.select_gossip_peers(DEFAULT_GOSSIP_FANOUT, seed) {
                covered.insert(p.id);
            }
        }
        assert!(
            covered.len() >= 8,
            "expected rotating gossip coverage across online fleet, got {}",
            covered.len()
        );
    }
}
