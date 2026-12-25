// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A client that leaves in the middle of a turn.
//!
//! The connection ends as soon as it reads the end of its input or fails to write, and with it
//! the tasks that read the output of the sessions. These adapters record that the client has left
//! and hide both from the connection, so that the sessions can be drained over it first.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use futures::{AsyncRead, AsyncWrite};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

/// What is known about a client that leaves, shared with the adapters of its streams.
#[derive(Clone, Default)]
pub(crate) struct Departure {
    /// Cancelled once the input has ended or the output has stopped taking data.
    pub(crate) left: CancellationToken,
    /// Cancel to let the connection see the end of its input, which fails the requests the
    /// client can no longer answer.
    pub(crate) end_input: CancellationToken,
    /// Cancel once the sessions have drained, to let the connection end.
    pub(crate) drained: CancellationToken,
}

impl Departure {
    pub(crate) fn input<R>(&self, inner: R) -> ClientInput<R> {
        ClientInput {
            inner,
            left: self.left.clone(),
            end_input: self.end_input.clone(),
            ended: Box::pin(self.end_input.clone().cancelled_owned()),
        }
    }

    pub(crate) fn output<W>(&self, inner: W) -> ClientOutput<W> {
        ClientOutput {
            inner,
            left: self.left.clone(),
            lost: false,
        }
    }
}

/// The input of a client, whose end or failure is passed on as an end, and only once
/// [`Departure::end_input`] is cancelled.
pub(crate) struct ClientInput<R> {
    inner: R,
    left: CancellationToken,
    end_input: CancellationToken,
    ended: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl<R: AsyncRead + Unpin> AsyncRead for ClientInput<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        // Polled before the input, so that the release wakes a read that waits on either.
        if this.end_input.is_cancelled() || this.ended.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Ok(0));
        }
        if this.left.is_cancelled() {
            return Poll::Pending;
        }
        match ready!(Pin::new(&mut this.inner).poll_read(cx, buf)) {
            Ok(read) if read > 0 || buf.is_empty() => return Poll::Ready(Ok(read)),
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "failed to read from the ACP client"),
        }
        this.left.cancel();
        Poll::Pending
    }
}

/// The output of a client, which discards what the client no longer takes.
pub(crate) struct ClientOutput<W> {
    inner: W,
    left: CancellationToken,
    lost: bool,
}

impl<W> ClientOutput<W> {
    fn lose(&mut self, error: &io::Error) {
        tracing::debug!(%error, "ACP client stopped reading, discarding its output");
        self.lost = true;
        self.left.cancel();
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ClientOutput<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if !this.lost {
            match ready!(Pin::new(&mut this.inner).poll_write(cx, buf)) {
                Ok(written) => return Poll::Ready(Ok(written)),
                Err(e) => this.lose(&e),
            }
        }
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.lost
            && let Err(e) = ready!(Pin::new(&mut this.inner).poll_flush(cx))
        {
            this.lose(&e);
        }
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.lost
            && let Err(e) = ready!(Pin::new(&mut this.inner).poll_close(cx))
        {
            this.lose(&e);
        }
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use futures::AsyncReadExt as _;

    use super::*;

    struct BrokenInput;

    impl AsyncRead for BrokenInput {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::Error::other("input gone")))
        }
    }

    #[tokio::test]
    async fn a_failed_read_is_the_client_leaving() {
        let departure = Departure::default();
        let mut input = departure.input(BrokenInput);
        let mut buf = [0; 8];
        let mut read = std::pin::pin!(input.read(&mut buf));

        assert!(futures::poll!(read.as_mut()).is_pending());
        assert!(departure.left.is_cancelled());

        departure.end_input.cancel();
        assert_eq!(read.await.unwrap(), 0);
    }
}
