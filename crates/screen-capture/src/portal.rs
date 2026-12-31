//! The ScreenCast portal (runs in tokio, before the capture thread): asks the user for a
//! monitor, or restores the previous choice with the stored token, and hands over the PipeWire
//! node and the connection that can see it.
//!
//! The portal keeps a session, and a dialog that waits for the user, for as long as the D-Bus
//! connection that asked for them is there. Each session here has a connection of its own, closed
//! with it: whatever the portal answers, or does not, nothing outlives a cancelled or failed
//! start. ashpd's own connection is one for the life of the process.
//!
//! Without a [`TokenStore`] the portal always asks, and the choice is only for that time: the one
//! remembered for the terminal is neither used nor changed.
//!
//! The restore token is never printed: ashpd's response type has no `Debug`, and the token only
//! travels as a [`RestoreToken`].

use crate::{
    Error,
    token::{RestoreToken, TokenStore},
};
use ashpd::{
    desktop::{
        PersistMode, ResponseError, Session,
        screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
    },
    zbus::Connection,
};
use futures_util::StreamExt;
use std::{future::Future, os::fd::OwnedFd, time::Duration};
use tokio::{sync::oneshot, task::JoinHandle, time::timeout};

/// How long the portal may take with each step that does not wait for the user. The first can
/// start the portal itself.
const STEP_LIMIT: Duration = Duration::from_secs(30);
/// How long it may take to end a session. Then the connection closes, which ends it too.
const CLOSE_LIMIT: Duration = Duration::from_secs(1);

/// An open ScreenCast session and the stream it shares.
pub struct PortalSession {
    connection: Connection,
    session: Session<Screencast>,
    pub node_id: u32,
    /// Size the portal reports; the negotiated PipeWire format is what counts
    pub size: Option<(i32, i32)>,
    /// PipeWire connection that can see only this node; taken by the capture thread
    pub fd: Option<OwnedFd>,
}

/// A session being opened in a task of its own. That task ends what it began however this goes:
/// told to stop, or with nobody waiting for the session any more.
pub struct Opening {
    /// Dropped, it tells the task to stop
    cancel: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

/// [`open`] in a task of its own, and its result.
pub fn start_opening(
    store: Option<TokenStore>,
) -> (Opening, oneshot::Receiver<Result<PortalSession, Error>>) {
    opening(|cancelled| async move { open(store.as_ref(), cancelled).await })
}

fn opening<F>(
    open: impl FnOnce(oneshot::Receiver<()>) -> F,
) -> (Opening, oneshot::Receiver<Result<PortalSession, Error>>)
where
    F: Future<Output = Result<PortalSession, Error>> + Send + 'static,
{
    let (cancel, cancelled) = oneshot::channel();
    let (opened, session) = oneshot::channel();
    let open = open(cancelled);
    let task = tokio::spawn(async move {
        if let Err(Ok(unwanted)) = opened.send(open.await) {
            let _ = unwanted.close().await;
        }
    });
    let cancel = Some(cancel);
    (Opening { cancel, task }, session)
}

impl Opening {
    /// Gives up on the session if it is not open yet, dialog and all, and waits for that.
    pub async fn stop(mut self) {
        self.cancel = None;
        let _ = (&mut self.task).await;
    }
}

/// Its connection closes with it.
impl Drop for Opening {
    fn drop(&mut self) {
        // Not told yet: the task still ends in order. Told, and not waited for: at once
        if self.cancel.is_none() {
            self.task.abort();
        }
    }
}

/// The dialog ended well, and without a screen.
#[derive(Debug)]
struct NothingChosen;

impl std::fmt::Display for NothingChosen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the portal returned no stream (was the dialog cancelled?)")
    }
}

impl std::error::Error for NothingChosen {}

/// Whether [`open`] failed because the user closed the dialog without choosing: nothing is wrong.
pub fn was_cancelled(error: &Error) -> bool {
    let answer = error.downcast_ref::<ashpd::Error>();
    matches!(
        answer,
        Some(ashpd::Error::Response(ResponseError::Cancelled))
    ) || error.is::<NothingChosen>()
}

/// Opens a session for one monitor with the cursor drawn into the frames. With a stored token
/// the portal may restore the previous choice without a dialog; the token it returns (a new one
/// each time) replaces the stored one. Token storage errors are reported and do not stop the
/// capture: without a token the portal just asks again.
///
/// Without a `store` the portal asks, and keeps nothing.
///
/// The user may take as long as they want over the dialog, until `cancelled` resolves. That one,
/// an error or a portal that does not answer end the session before this returns.
pub async fn open<C>(
    store: Option<&TokenStore>,
    cancelled: impl Future<Output = C>,
) -> Result<PortalSession, Error> {
    let connection = in_time(Connection::session()).await?;
    open_on(connection, store, cancelled).await
}

async fn open_on<C>(
    connection: Connection,
    store: Option<&TokenStore>,
    cancelled: impl Future<Output = C>,
) -> Result<PortalSession, Error> {
    let mut session = None;
    let error = tokio::select! {
        opened = ask(&connection, store, &mut session) => match opened {
            Ok(opened) => return Ok(opened),
            Err(e) => e,
        },
        _ = cancelled => "cancelled".into(),
    };
    // What went wrong is the error above, not this
    let _ = end(session, connection).await;
    Err(error)
}

/// One step of the portal's, within [`STEP_LIMIT`].
async fn in_time<T, E: Into<ashpd::Error>>(
    step: impl Future<Output = Result<T, E>>,
) -> Result<T, Error> {
    match timeout(STEP_LIMIT, step).await {
        Ok(done) => Ok(done.map_err(Into::into)?),
        Err(_) => Err(format!("no answer in {} s", STEP_LIMIT.as_secs()).into()),
    }
}

/// Ends `session` so the compositor stops sharing (it does not end on drop), then the connection,
/// even if that failed.
async fn end(session: Option<Session<Screencast>>, connection: Connection) -> Result<(), Error> {
    let ended = match &session {
        Some(session) => match timeout(CLOSE_LIMIT, session.close()).await {
            Ok(closed) => closed.map_err(Into::into),
            Err(_) => Err("no answer".into()),
        },
        None => Ok(()),
    };
    let _ = timeout(CLOSE_LIMIT, connection.close()).await;
    ended
}

/// [`open_on`]'s questions. `session_slot` has the session from the moment there is one.
async fn ask(
    connection: &Connection,
    store: Option<&TokenStore>,
    session_slot: &mut Option<Session<Screencast>>,
) -> Result<PortalSession, Error> {
    let token = store.and_then(|store| {
        store.load().unwrap_or_else(|e| {
            eprintln!("portal: ignoring the stored restore token: {e}");
            None
        })
    });
    let persist = match store {
        Some(_) => PersistMode::ExplicitlyRevoked,
        None => PersistMode::DoNot,
    };
    eprintln!(
        "portal: {}",
        if token.is_some() {
            "restoring the previous screen choice"
        } else {
            "asking which screen to share (dialog)"
        }
    );

    let proxy = in_time(Screencast::with_connection(connection.clone())).await?;
    let session = in_time(proxy.create_session(Default::default())).await?;
    let session = session_slot.insert(session);
    in_time(
        proxy.select_sources(
            session,
            SelectSourcesOptions::default()
                .set_sources(SourceType::MONITOR)
                .set_cursor_mode(CursorMode::EMBEDDED)
                .set_multiple(false)
                .set_persist_mode(persist)
                .set_restore_token(token.as_ref().map(RestoreToken::as_str)),
        ),
    )
    .await?;
    // Without a limit: the user is choosing
    let response = proxy
        .start(session, None, Default::default())
        .await?
        .response()?;

    if let Some(store) = store {
        match response.restore_token() {
            Some(new) => match RestoreToken::new(new.to_owned()) {
                Some(new) => {
                    if let Err(e) = store.save(&new) {
                        eprintln!("portal: could not save the restore token: {e}");
                    }
                }
                None => eprintln!("portal: the restore token it returned is malformed; not saved"),
            },
            None => eprintln!("portal: no restore token returned; the dialog will show next time"),
        }
    }

    let stream = response.streams().first().ok_or(NothingChosen)?;
    let node_id = stream.pipe_wire_node_id();
    let size = stream.size();
    let fd = in_time(proxy.open_pipe_wire_remote(session, Default::default())).await?;
    let session = session_slot.take().ok_or("the session is gone")?;

    Ok(PortalSession {
        connection: connection.clone(),
        session,
        node_id,
        size,
        fd: Some(fd),
    })
}

impl PortalSession {
    /// Resolves when the portal closes the session (the user stopped sharing). If the signal
    /// cannot be watched it never resolves: the stream going Unconnected still reports it.
    pub async fn closed(&self) {
        match self.session.receive_closed().await {
            Ok(mut closed) => {
                closed.next().await;
            }
            Err(e) => {
                eprintln!("portal: cannot watch for the session closing: {e}");
                std::future::pending::<()>().await;
            }
        }
    }

    /// Ends the session so the compositor stops sharing. The connection closes even if the portal
    /// refuses, or does not answer.
    pub async fn close(self) -> Result<(), Error> {
        end(Some(self.session), self.connection).await
    }
}

#[cfg(test)]
mod tests;
