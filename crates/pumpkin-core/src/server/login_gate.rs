use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use pumpkin_util::text::TextComponent;
use tokio::sync::oneshot;
use uuid::Uuid;

/// How long a deferred login may wait before it is refused.
pub const LOGIN_DEFER_TIMEOUT: Duration = Duration::from_secs(30);

/// Lets plugins hold a joining player at the end of login while they do async work, such as
/// loading data or taking a network-wide session lock.
///
/// A plugin calls [`defer`](Self::defer) while handling `AsyncPlayerPreLoginEvent` and later
/// [`resume`](Self::resume)s the token. The login continues once every deferral for the player
/// has resumed, and is refused if any of them passes a kick message or the timeout runs out.
///
/// A connection can still end between a resumed login and the join, without a leave event. A plugin
/// that did something for the login finds out with [`is_connected`](Self::is_connected).
#[derive(Default)]
pub struct LoginGate {
    next_token: AtomicU32,
    senders: Mutex<HashMap<u32, oneshot::Sender<Option<TextComponent>>>>,
    waiting: Mutex<HashMap<Uuid, Vec<Deferral>>>,
    /// The connection each token belongs to, for as long as that exists.
    connections: Mutex<HashMap<u32, Weak<()>>>,
}

struct Deferral {
    resumed: oneshot::Receiver<Option<TextComponent>>,
    connection: Arc<()>,
}

/// Belongs to a connection whose login was deferred. Its tokens count as connected until it is
/// dropped, so it is kept until the connection has ended.
#[derive(Default)]
pub struct HeldLogin(Vec<Arc<()>>);

impl LoginGate {
    /// Adds a deferral for `player` and returns the token that resumes it.
    pub fn defer(&self, player: Uuid) -> u32 {
        let token = self
            .next_token
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        let (sender, receiver) = oneshot::channel();
        self.senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(token, sender);
        let connection = Arc::new(());
        {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            connections.retain(|_, connection| connection.strong_count() > 0);
            connections.insert(token, Arc::downgrade(&connection))
        };
        self.waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(player)
            .or_default()
            .push(Deferral {
                resumed: receiver,
                connection,
            });
        token
    }

    /// Resumes a deferral; a `kick_message` refuses the login. Returns false for an unknown token.
    pub fn resume(&self, token: u32, kick_message: Option<TextComponent>) -> bool {
        let sender = self
            .senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&token);
        sender.is_some_and(|sender| sender.send(kick_message).is_ok())
    }

    /// Whether the connection that a token was handed out for still exists, in login or in the
    /// world. False for an unknown token.
    pub fn is_connected(&self, token: u32) -> bool {
        self.connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&token)
            .is_some_and(|connection| connection.strong_count() > 0)
    }

    /// Waits for every deferral of `player`. The connection keeps what this returns until it ends;
    /// the error is the kick message of a refused login.
    pub async fn wait(&self, player: Uuid) -> Result<HeldLogin, TextComponent> {
        let deferrals = self
            .waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&player)
            .unwrap_or_default();
        let mut held = HeldLogin::default();
        for deferral in deferrals {
            match tokio::time::timeout(LOGIN_DEFER_TIMEOUT, deferral.resumed).await {
                Ok(Ok(None)) => held.0.push(deferral.connection),
                Ok(Ok(Some(kick_message))) => return Err(kick_message),
                // The plugin dropped the token (unloaded) or never resumed it.
                Ok(Err(_)) | Err(_) => return Err(TextComponent::text("Login timed out")),
            }
        }
        Ok(held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waits_for_every_deferral_and_reports_a_refusal() {
        let gate = LoginGate::default();
        let player = Uuid::new_v4();
        let first = gate.defer(player);
        let second = gate.defer(player);
        assert!(gate.resume(first, None));
        assert!(gate.resume(second, Some(TextComponent::text("no session"))));
        assert!(gate.wait(player).await.is_err());
        assert!(!gate.resume(first, None));
    }

    #[tokio::test]
    async fn a_player_without_deferrals_is_not_held() {
        let gate = LoginGate::default();
        assert!(gate.wait(Uuid::new_v4()).await.is_ok());
    }

    #[tokio::test]
    async fn a_token_is_connected_until_its_connection_ends() {
        let gate = LoginGate::default();
        let player = Uuid::new_v4();
        let first = gate.defer(player);
        let second = gate.defer(player);
        assert!(gate.is_connected(first));
        gate.resume(first, None);
        gate.resume(second, None);
        let connection = gate.wait(player).await;
        assert!(connection.is_ok());
        assert!(gate.is_connected(first) && gate.is_connected(second));
        // The same player logs in again while the connection from before is still there.
        let again = gate.defer(player);
        drop(connection);
        assert!(!gate.is_connected(first) && !gate.is_connected(second));
        assert!(gate.is_connected(again));
    }

    #[tokio::test]
    async fn a_refused_login_is_not_connected() {
        let gate = LoginGate::default();
        let player = Uuid::new_v4();
        let token = gate.defer(player);
        gate.resume(token, Some(TextComponent::text("no session")));
        assert!(gate.wait(player).await.is_err());
        assert!(!gate.is_connected(token));
        assert!(!gate.is_connected(token + 1));
    }

    #[tokio::test]
    async fn ended_connections_are_forgotten() {
        let gate = LoginGate::default();
        for _ in 0..100 {
            let player = Uuid::new_v4();
            let token = gate.defer(player);
            gate.resume(token, None);
            drop(gate.wait(player).await);
        }
        assert!(gate.connections.lock().unwrap().len() <= 1);
    }
}
