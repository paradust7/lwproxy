use std::time::Duration;

use anyhow::Context;
use bytes::Bytes;
use bytes::BytesMut;
use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;
use tokio::sync::mpsc::UnboundedSender;
use web_transport_quinn::quinn::ConnectionError;
use web_transport_quinn::quinn::SendDatagramError;
use web_transport_quinn::quinn::TransportErrorCode;
use web_transport_quinn::RecvStream;
use web_transport_quinn::Request;
use web_transport_quinn::SendStream;
use web_transport_quinn::Session;
use web_transport_quinn::SessionError;
use web_transport_quinn::WebTransportError;

use crate::service::commands::CommandProcessor;
use crate::service::commands::MAX_COMMAND_SIZE;
use crate::service::lease::ProxyLease;
use crate::service::ProxyClientHandle;
use crate::service::ProxyServiceHandle;

pub static READ_BUFFER_SIZE: usize = 16384;

/// How long a session that is ending waits for the client to take what was
/// already written to the stream, before closing regardless.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Session close codes.
const CLOSE_DONE: u32 = 0;
const CLOSE_ERROR: u32 = 1;

pub struct WebTransportClientRunner {
    service: ProxyServiceHandle,
    lease: Option<ProxyLease>,
    send: Option<SendStream>,
    relay_tx: Option<UnboundedSender<Bytes>>,
    relay_udp: bool,
    // Partial command, waiting for the rest of the line to arrive.
    cmdbuf: BytesMut,
}

impl WebTransportClientRunner {
    pub fn new(service: ProxyServiceHandle) -> Self {
        Self {
            service,
            lease: None,
            send: None,
            relay_tx: None,
            relay_udp: false,
            cmdbuf: BytesMut::new(),
        }
    }

    pub fn run(self, request: Request) {
        tokio::spawn(async move {
            let result = self.run_inner(request).await;
            if let Err(err) = result {
                log::error!("WebTransport error: {}", err);
            }
        });
    }

    pub async fn run_inner(mut self, request: Request) -> anyhow::Result<()> {
        let session = request.ok().await.context("WebTransport accept")?;
        let client = self
            .service
            .new_client("WebTransport", session.remote_address())
            .await;

        let res = match self.handle_session(&client, &session).await {
            Ok(()) => {
                self.shutdown(&client, &session).await;
                Ok(())
            }
            Err(err) => match closed_by_peer(&session) {
                Some(reason) => {
                    log::info!("C{}: Session closed by client ({})", client.id(), reason);
                    Ok(())
                }
                None => {
                    session.close(CLOSE_ERROR, b"Error");
                    Err(err)
                }
            },
        };
        self.service.remove_client(client, res.err()).await;
        Ok(())
    }

    /// Runs the session until it should end. Ok means it is to be ended
    /// cleanly, and an error that the session failed or the client went away.
    async fn handle_session(
        &mut self,
        client: &ProxyClientHandle,
        session: &Session,
    ) -> anyhow::Result<()> {
        let (relay_tx, mut relay_rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
        self.relay_tx = Some(relay_tx);
        let mut recv: Option<BufReader<RecvStream>> = None;
        loop {
            // Wait for a bidirectional stream or datagram.
            tokio::select! {
                res = session.accept_bi() => {
                    // We expect exactly one stream.
                    if self.send.is_some() || recv.is_some() {
                        anyhow::bail!("Not expecting multiple streams");
                    }
                    let (s, r) = res?;
                    self.send = Some(s);
                    recv = Some(BufReader::with_capacity(READ_BUFFER_SIZE, r));
                },
                res = session.accept_uni() => {
                    let _ = res?;
                    anyhow::bail!("Not expecting unidirectional stream");
                },
                data = async { recv.as_mut().unwrap().fill_buf().await }, if recv.is_some() => {
                    let data = data?;
                    let available = data.len();
                    if available == 0 {
                        // The client closed its side of the stream. Stop
                        // polling it, or the read would complete immediately
                        // forever.
                        recv = None;
                        // A bound link carries its traffic in datagrams, so
                        // it has no further use for the stream. Without a
                        // lease no command can be sent any more, and a
                        // stream relay has no half-close, so either of those
                        // ends here, as a WebSocket would.
                        if self.lease.is_none() || !self.relay_udp {
                            return Ok(());
                        }
                    } else {
                        self.handle_data(client, data).await?;
                        recv.as_mut().unwrap().consume(available);
                    }
                },
                res = session.read_datagram() => {
                    let msg = res?;
                    self.handle_datagram(msg)?
                },
                r = relay_rx.recv() => {
                    if self.handle_relay(client, r, session).await? {
                        return Ok(());
                    }
                },
            };
        }
    }

    /// Ends the session cleanly: the lease is let go, then the client is
    /// given a chance to read whatever is still on its way, as a WebSocket
    /// close would let it.
    async fn shutdown(&mut self, client: &ProxyClientHandle, session: &Session) {
        self.lease = None;
        if let Some(send) = self.send.as_mut() {
            // Closing the session throws away stream data that has not been
            // delivered yet, so wait for it to be acknowledged first.
            if send.finish().is_ok() {
                if tokio::time::timeout(DRAIN_TIMEOUT, send.stopped())
                    .await
                    .is_err()
                {
                    log::info!(
                        "C{}: Timed out delivering the rest of the stream",
                        client.id()
                    );
                }
            }
        }
        session.close(CLOSE_DONE, b"Done");
    }

    /// Handles what came over the relay from the lease. Returns true when
    /// the lease is over, and with it the session.
    async fn handle_relay(
        &mut self,
        client: &ProxyClientHandle,
        r: Option<Bytes>,
        session: &Session,
    ) -> anyhow::Result<bool> {
        let data = match r {
            Some(data) => data,
            // The relay is shut down to indicate close.
            None => return Ok(true),
        };
        if data.is_empty() {
            // This might signal the end of the lease.
            if let Some(lease) = &self.lease {
                if !lease.is_live() {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        if self.relay_udp {
            match session.send_datagram(data) {
                Ok(()) => {}
                Err(SessionError::SendDatagramError(SendDatagramError::TooLarge)) => {
                    // Like any UDP datagram that doesn't fit the path, it
                    // is lost, and the link carries on.
                    log::info!(
                        "C{}: Dropping datagram too large for the session",
                        client.id()
                    );
                }
                Err(err) => return Err(err.into()),
            }
        } else {
            self.send.as_mut().unwrap().write_all(&data).await?;
        }
        Ok(false)
    }

    /// Handle bytes arriving on the command stream. All of `data` is consumed,
    /// with anything short of a full command held in cmdbuf until the rest of
    /// it arrives.
    async fn handle_data(&mut self, client: &ProxyClientHandle, data: &[u8]) -> anyhow::Result<()> {
        if self.lease.is_some() {
            return self.relay_stream(data);
        }
        self.cmdbuf.extend_from_slice(data);
        // When there's no lease, interpret the data as commands separated by \n
        while self.lease.is_none() {
            let nlpos = match self.cmdbuf.iter().position(|&b| b == b'\n') {
                Some(nlpos) => nlpos,
                None => {
                    if self.cmdbuf.len() >= MAX_COMMAND_SIZE {
                        anyhow::bail!("Command grew too large in buffer")
                    }
                    // Wait for the rest of the command.
                    return Ok(());
                }
            };
            // Take the command and the newline terminating it.
            let cmd = self.cmdbuf.split_to(nlpos + 1);
            let proc = CommandProcessor::new(&self.service, client);
            let result = proc
                .handle_command(&cmd[..nlpos], &mut self.relay_tx)
                .await?;
            if result.new_lease.is_some() {
                self.lease = result.new_lease;
                self.relay_udp = result.relay_udp;
            }
            self.send
                .as_mut()
                .unwrap()
                .write_all(result.response.as_bytes())
                .await?;
            self.send.as_mut().unwrap().write_all(b"\n").await?;
        }
        // Whatever followed the command that established the lease is stream data.
        let remainder = self.cmdbuf.split();
        self.relay_stream(&remainder)
    }

    fn relay_stream(&self, data: &[u8]) -> anyhow::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if self.relay_udp {
            anyhow::bail!("Got data on a datagram-only session");
        }
        self.lease
            .as_ref()
            .unwrap()
            .send(Bytes::copy_from_slice(data))?;
        Ok(())
    }

    fn handle_datagram(&mut self, msg: Bytes) -> anyhow::Result<()> {
        // Datagrams are only of use on a bound link. Anywhere else they are
        // dropped, as a stray UDP datagram would be.
        if let Some(lease) = &self.lease {
            if self.relay_udp {
                lease.send(msg)?;
            }
        }
        Ok(())
    }
}

/// Why the session was closed, when it was the client that closed it.
///
/// A client closing the session shows up as a WebTransport close, carrying
/// the code from its close capsule, or from the connection close when it
/// closed the connection outright. A close with a code outside the
/// WebTransport range, or a plain QUIC close without error, is still the
/// client's doing. Whatever the code, it is the client's choice, as any close
/// frame is on a WebSocket.
fn closed_by_peer(session: &Session) -> Option<SessionError> {
    let reason = session.close_reason()?;
    let by_peer = match &reason {
        SessionError::WebTransportError(WebTransportError::Closed(..)) => true,
        SessionError::ConnectionError(ConnectionError::ApplicationClosed(_)) => true,
        SessionError::ConnectionError(ConnectionError::ConnectionClosed(close)) => {
            close.error_code == TransportErrorCode::NO_ERROR
        }
        _ => false,
    };
    by_peer.then_some(reason)
}
