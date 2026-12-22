//! A loopback stand-in for the serial gateway's UDP management port, starting from the bench
//! gateway's parameters.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result};
use plestev_devices::gateway::{Block, Packet};
use tokio::{net::UdpSocket, task::JoinHandle};
use tracing::{debug, warn};

struct State {
    block: Mutex<Block>,
    ignore_writes: AtomicBool,
}

pub struct ManagementSimulator {
    address: SocketAddr,
    state: Arc<State>,
    task: JoinHandle<()>,
}

impl ManagementSimulator {
    pub async fn start() -> Result<Self> {
        let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .context("bind loopback gateway management port")?;
        let address = socket.local_addr()?;
        let state = Arc::new(State {
            block: Mutex::new(Block::bench()),
            ignore_writes: AtomicBool::new(false),
        });
        let task_state = Arc::clone(&state);
        let task = tokio::spawn(async move {
            let mut buffer = [0; 1500];
            loop {
                let (len, peer) = match socket.recv_from(&mut buffer).await {
                    Ok(received) => received,
                    Err(error) => {
                        warn!(%error, "simulated gateway management port stopped");
                        return;
                    }
                };
                let Some(reply) =
                    Packet::decode(&buffer[..len]).and_then(|request| task_state.answer(request))
                else {
                    continue;
                };
                if let Err(error) = socket.send_to(&reply.encode(), peer).await {
                    warn!(%error, %peer, "simulated gateway could not reply");
                }
            }
        });
        debug!(%address, "started simulated gateway management port");
        Ok(Self {
            address,
            state,
            task,
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn block(&self) -> Block {
        self.state.block().clone()
    }

    /// Makes the gateway drop writes without a reply, as one that missed the packet would.
    pub fn ignore_writes(&self, ignore: bool) {
        self.state.ignore_writes.store(ignore, Ordering::Relaxed);
    }

    /// Replaces the parameters, for example to require a key for changes.
    pub fn set_block(&self, block: Block) {
        *self.state.block() = block;
    }
}

impl State {
    fn block(&self) -> std::sync::MutexGuard<'_, Block> {
        self.block.lock().expect("simulated gateway mutex poisoned")
    }

    /// Like the hardware, stays silent about writes for another gateway.
    fn answer(&self, request: Packet) -> Option<Packet> {
        let mut block = self.block();
        match request {
            Packet::Search => Some(Packet::Parameters(block.clone())),
            Packet::Write(new) if new.device_id() == block.device_id() => {
                if self.ignore_writes.load(Ordering::Relaxed) {
                    None
                } else if block.key_required() {
                    Some(Packet::Refused)
                } else {
                    *block = new;
                    Some(Packet::Parameters(block.clone()))
                }
            }
            Packet::Write(_) | Packet::Parameters(_) | Packet::Refused => None,
        }
    }
}

impl Drop for ManagementSimulator {
    fn drop(&mut self) {
        self.task.abort();
    }
}
