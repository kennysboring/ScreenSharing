//! The ScreenCast portal (runs in tokio, before the capture thread): asks the user for a
//! monitor, or restores the previous choice with the stored token, and hands over the PipeWire
//! node and the connection that can see it.
//!
//! The restore token is never printed: ashpd's response type has no `Debug`, and the token only
//! travels as a [`RestoreToken`].

use crate::{
    Error,
    token::{RestoreToken, TokenStore},
};
use ashpd::desktop::{
    PersistMode, Session,
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
};
use futures_util::StreamExt;
use std::os::fd::OwnedFd;

/// An open ScreenCast session and the stream it shares.
pub struct PortalSession {
    proxy: Screencast,
    session: Session<Screencast>,
    pub node_id: u32,
    /// Size the portal reports; the negotiated PipeWire format is what counts
    pub size: Option<(i32, i32)>,
    /// PipeWire connection that can see only this node; taken by the capture thread
    pub fd: Option<OwnedFd>,
}

/// Opens a session for one monitor with the cursor drawn into the frames. With a stored token
/// the portal may restore the previous choice without a dialog; the token it returns (a new one
/// each time) replaces the stored one. Token storage errors are reported and do not stop the
/// capture: without a token the portal just asks again.
pub async fn open(store: &TokenStore) -> Result<PortalSession, Error> {
    let token = store.load().unwrap_or_else(|e| {
        eprintln!("portal: ignoring the stored restore token: {e}");
        None
    });
    eprintln!(
        "portal: {}",
        if token.is_some() {
            "restoring the previous screen choice"
        } else {
            "asking which screen to share (dialog)"
        }
    );

    let proxy = Screencast::new().await?;
    let session = proxy.create_session(Default::default()).await?;
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_sources(SourceType::MONITOR)
                .set_cursor_mode(CursorMode::EMBEDDED)
                .set_multiple(false)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token.as_ref().map(RestoreToken::as_str)),
        )
        .await?;
    let response = proxy
        .start(&session, None, Default::default())
        .await?
        .response()?;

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

    let stream = response
        .streams()
        .first()
        .ok_or("the portal returned no stream (was the dialog cancelled?)")?;
    let node_id = stream.pipe_wire_node_id();
    let size = stream.size();
    let fd = proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await?;

    Ok(PortalSession {
        proxy,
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

    /// Ends the session so the compositor stops sharing (it does not close on drop).
    pub async fn close(self) -> Result<(), Error> {
        let PortalSession { proxy, session, .. } = self;
        let result = session.close().await;
        drop(proxy);
        Ok(result?)
    }
}
