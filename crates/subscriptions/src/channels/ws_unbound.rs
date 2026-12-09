//! Slots for WebSocket connections that have not bound yet.
//!
//! The slots are one pool for the server
//! ([`SubscriptionConfig::ws_max_unbound_connections`](crate::SubscriptionConfig::ws_max_unbound_connections)).
//! One peer, and one tenant, holds at most a share of them
//! ([`SubscriptionConfig::ws_unbound_connection_share`](crate::SubscriptionConfig::ws_unbound_connection_share)),
//! so connections that are held open without binding leave slots for other
//! peers and tenants (#3641).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Why a connection was given no slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnboundWsRefusal {
    /// Every slot of the server is held.
    Server,
    /// The peer holds its share of the slots.
    Peer,
    /// The tenant holds its share of the slots.
    Tenant,
}

/// Slots held, by peer and by tenant. A key is present only while it holds a
/// slot, so each map has at most as many entries as there are slots.
#[derive(Default)]
struct Holders {
    peers: HashMap<String, usize>,
    tenants: HashMap<String, usize>,
}

/// The slots for connections that are waiting to bind.
pub(crate) struct UnboundWsSlots {
    slots: Arc<Semaphore>,
    share: usize,
    holders: Arc<Mutex<Holders>>,
}

impl UnboundWsSlots {
    /// `limit` slots in all, of which one peer or one tenant holds at most
    /// `share`.
    pub(crate) fn new(limit: usize, share: usize) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(limit)),
            share,
            holders: Arc::new(Mutex::new(Holders::default())),
        }
    }

    /// Reserves a slot for a connection from `peer`, counted against `tenant`
    /// as well when there is one.
    pub(crate) fn try_reserve(
        &self,
        peer: &str,
        tenant: Option<&str>,
    ) -> Result<UnboundWsSlot, UnboundWsRefusal> {
        let mut holders = lock(&self.holders);
        if holders.peers.get(peer).copied().unwrap_or(0) >= self.share {
            return Err(UnboundWsRefusal::Peer);
        }
        if let Some(tenant) = tenant
            && holders.tenants.get(tenant).copied().unwrap_or(0) >= self.share
        {
            return Err(UnboundWsRefusal::Tenant);
        }
        let permit = Arc::clone(&self.slots)
            .try_acquire_owned()
            .map_err(|_| UnboundWsRefusal::Server)?;
        *holders.peers.entry(peer.to_string()).or_insert(0) += 1;
        if let Some(tenant) = tenant {
            *holders.tenants.entry(tenant.to_string()).or_insert(0) += 1;
        }
        Ok(UnboundWsSlot {
            _permit: permit,
            holders: Arc::clone(&self.holders),
            peer: peer.to_string(),
            tenant: tenant.map(str::to_string),
        })
    }
}

/// One slot among the connections waiting to bind. Dropping it gives the slot
/// back to the server, the peer and the tenant.
pub struct UnboundWsSlot {
    _permit: OwnedSemaphorePermit,
    holders: Arc<Mutex<Holders>>,
    peer: String,
    tenant: Option<String>,
}

impl Drop for UnboundWsSlot {
    fn drop(&mut self) {
        let mut holders = lock(&self.holders);
        release(&mut holders.peers, &self.peer);
        if let Some(tenant) = &self.tenant {
            release(&mut holders.tenants, tenant);
        }
    }
}

fn lock(holders: &Mutex<Holders>) -> MutexGuard<'_, Holders> {
    holders.lock().unwrap_or_else(PoisonError::into_inner)
}

fn release(held: &mut HashMap<String, usize>, key: &str) {
    if let Some(count) = held.get_mut(key) {
        *count -= 1;
        if *count == 0 {
            held.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{UnboundWsRefusal, UnboundWsSlots};

    fn refusal(slots: &UnboundWsSlots, peer: &str, tenant: Option<&str>) -> UnboundWsRefusal {
        match slots.try_reserve(peer, tenant) {
            Ok(_) => panic!("the slot is refused"),
            Err(refusal) => refusal,
        }
    }

    #[test]
    fn a_peer_at_its_share_does_not_refuse_another_peer() {
        let slots = UnboundWsSlots::new(4, 2);
        let _held: Vec<_> = (0..2)
            .map(|_| slots.try_reserve("192.0.2.1", None).expect("within share"))
            .collect();

        assert_eq!(refusal(&slots, "192.0.2.1", None), UnboundWsRefusal::Peer);
        assert!(slots.try_reserve("192.0.2.2", None).is_ok());
    }

    #[test]
    fn a_tenant_at_its_share_does_not_refuse_another_tenant() {
        let slots = UnboundWsSlots::new(4, 2);
        let _held: Vec<_> = ["192.0.2.1", "192.0.2.2"]
            .into_iter()
            .map(|peer| slots.try_reserve(peer, Some("a")).expect("within share"))
            .collect();

        assert_eq!(
            refusal(&slots, "192.0.2.3", Some("a")),
            UnboundWsRefusal::Tenant
        );
        assert!(slots.try_reserve("192.0.2.3", Some("b")).is_ok());
        assert!(
            slots.try_reserve("192.0.2.4", None).is_ok(),
            "a connection counted against no tenant is not held to a tenant's share"
        );
    }

    #[test]
    fn every_slot_held_refuses_any_peer_and_tenant() {
        let slots = UnboundWsSlots::new(2, 1);
        let _first = slots.try_reserve("192.0.2.1", Some("a")).expect("free");
        let _second = slots.try_reserve("192.0.2.2", Some("b")).expect("free");

        assert_eq!(
            refusal(&slots, "192.0.2.3", Some("c")),
            UnboundWsRefusal::Server
        );
    }

    #[test]
    fn a_dropped_slot_is_given_back_to_its_peer_and_tenant() {
        let slots = UnboundWsSlots::new(2, 1);
        let held = slots.try_reserve("192.0.2.1", Some("a")).expect("free");
        assert_eq!(
            refusal(&slots, "192.0.2.1", Some("b")),
            UnboundWsRefusal::Peer
        );
        assert_eq!(
            refusal(&slots, "192.0.2.2", Some("a")),
            UnboundWsRefusal::Tenant
        );

        drop(held);
        let _again = slots
            .try_reserve("192.0.2.1", Some("a"))
            .expect("given back");
        let holders = super::lock(&slots.holders);
        assert_eq!(holders.peers.len(), 1);
        assert_eq!(holders.tenants.len(), 1);
    }

    #[test]
    fn a_refused_reservation_counts_against_nobody() {
        let slots = UnboundWsSlots::new(1, 1);
        let held = slots.try_reserve("192.0.2.1", None).expect("free");
        assert_eq!(
            refusal(&slots, "192.0.2.2", Some("a")),
            UnboundWsRefusal::Server
        );

        drop(held);
        assert!(slots.try_reserve("192.0.2.2", Some("a")).is_ok());
    }
}
