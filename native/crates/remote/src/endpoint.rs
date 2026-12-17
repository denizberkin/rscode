//! Where a window's server is reached, kept for its reconnections (remoteAgentConnection.ts `PersistentConnection`
//! `_runReconnectingLoop`): each attempt asks the resolver again only when the last address stopped working, so the
//! window's connections share one new ssh tunnel. The window hears how its connections fare through one listener.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::connection::{Address, ConnectionType};
use crate::ssh::Tunnel;

/// remoteAgentConnection.ts `PersistentConnectionEventType`, of one of the window's connections.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// `ConnectionLost`: the next attempt starts after `retry_in`.
    Lost { kind: ConnectionType, attempt: u32, retry_in: Duration },
    /// `ReconnectionRunning`.
    Reconnecting { kind: ConnectionType, attempt: u32 },
    /// `ConnectionGain`.
    Reconnected { kind: ConnectionType },
    /// `ReconnectionPermanentFailure`: the server no longer knows the connection, or the grace time passed.
    Failed { kind: ConnectionType, reason: String },
}

type Listener = Arc<dyn Fn(Event) + Send + Sync>;

pub struct Endpoint {
    /// The authority to resolve again; none for a fixed address.
    authority: Option<String>,
    current: Mutex<Current>,
    listener: Mutex<Option<Listener>>,
    /// Counts Reconnect Now: the waits it finds running end at once.
    now: AtomicU64,
}

struct Current {
    address: Address,
    /// Counts the resolutions, so concurrent reconnections resolve once.
    generation: u64,
    /// The ssh tunnel to the address, ended when it is replaced or the endpoint drops.
    _tunnel: Option<Tunnel>,
}

impl Endpoint {
    /// The server of `authority`, resolved now (the ssh tunnel opened) and again when a reconnection needs it.
    pub fn resolve(authority: &str, progress: &dyn Fn(&str)) -> anyhow::Result<Arc<Endpoint>> {
        let resolved = crate::resolver::resolve(authority, progress)?;
        let current = Current { address: resolved.address, generation: 0, _tunnel: resolved.tunnel };
        Ok(Arc::new(Endpoint { authority: Some(authority.to_owned()), current: Mutex::new(current), listener: Mutex::new(None), now: AtomicU64::new(0) }))
    }

    /// A server at `address`, which reconnections try again as it is.
    pub fn fixed(address: Address) -> Arc<Endpoint> {
        let current = Current { address, generation: 0, _tunnel: None };
        Arc::new(Endpoint { authority: None, current: Mutex::new(current), listener: Mutex::new(None), now: AtomicU64::new(0) })
    }

    /// The address to connect to, and its generation for `refresh`.
    pub fn address(&self) -> (Address, u64) {
        let current = self.current.lock().expect("endpoint");
        (current.address.clone(), current.generation)
    }

    /// The address after `generation`'s stopped working: resolved again (a new tunnel, the server started if it no
    /// longer runs) unless another connection did so already.
    pub(crate) fn refresh(&self, generation: u64) -> anyhow::Result<(Address, u64)> {
        let mut current = self.current.lock().expect("endpoint");
        let Some(authority) = &self.authority else { return Ok((current.address.clone(), current.generation)) };
        if current.generation != generation {
            return Ok((current.address.clone(), current.generation));
        }
        // The old tunnel goes first: its ssh may hold the link the new one needs.
        current._tunnel = None;
        let resolved = crate::resolver::resolve(authority, &|message: &str| eprintln!("[remote] {authority}: {message}"))?;
        current.address = resolved.address;
        current._tunnel = resolved.tunnel;
        current.generation += 1;
        Ok((current.address.clone(), current.generation))
    }

    /// The window's listener of its connections' losses and reconnections; called on their reader threads.
    pub fn set_listener(&self, listener: impl Fn(Event) + Send + Sync + 'static) {
        *self.listener.lock().expect("listener") = Some(Arc::new(listener));
    }

    pub(crate) fn emit(&self, event: Event) {
        let listener = self.listener.lock().expect("listener").clone();
        match listener {
            Some(listener) => listener(event),
            None => eprintln!("[remote] {event:?}"),
        }
    }

    /// `Reconnect Now`: the connections waiting to reconnect try at once.
    pub fn reconnect_now(&self) {
        self.now.fetch_add(1, Ordering::SeqCst);
    }

    /// Waits `duration` unless Reconnect Now or `cancelled` ends it sooner.
    pub(crate) fn wait(&self, duration: Duration, cancelled: &dyn Fn() -> bool) {
        let (started, now) = (Instant::now(), self.now.load(Ordering::SeqCst));
        while started.elapsed() < duration && !cancelled() && self.now.load(Ordering::SeqCst) == now {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
