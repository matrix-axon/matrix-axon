//! A request body the page writes in chunks (ADR 0149).
//!
//! The page reserves a body with `open_body`, sends the request with `send`,
//! and hands over its bytes a chunk at a time with `write_body`. Between the
//! two sides is a channel that holds one chunk, so a write waits while the
//! body is full: that is the backpressure, and what the plugin holds for one
//! upload is a chunk or two, whatever the file's size.
//!
//! The body's receiving end lives in a [`Source`] rather than in a request, so
//! that a request that never took any of it can be sent again (ADR 0149 § 7):
//! a [`StreamedBody`] dropped before it yielded a byte hands the receiver
//! back.

use std::error::Error as StdError;
use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{ready, Context, Poll};

use hyper::body::{Body as HttpBody, Bytes, Frame, SizeHint};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// The most a body may declare: far above any homeserver's upload limit in
/// use (production allows 1 GB). A bound on a mistake, not on memory, since a
/// body never holds more than one waiting chunk whatever it declares.
pub(crate) const MAX_LENGTH: u64 = 16 << 30;

/// A new body of `length` bytes: the end the page writes to, and the source
/// requests take it from.
pub(crate) fn channel(length: u64) -> (mpsc::Sender<Bytes>, Arc<Source>) {
    // One chunk waiting, besides the one hyper is writing (ADR 0149 § 3).
    let (tx, rx) = mpsc::channel(1);
    let source = Arc::new(Source {
        length,
        rx: Mutex::new(Some(rx)),
        answered: CancellationToken::new(),
    });
    (tx, source)
}

pub(crate) struct Source {
    length: u64,
    /// `None` while a request holds it, and for good once one took a chunk.
    rx: Mutex<Option<mpsc::Receiver<Bytes>>>,
    /// Cancelled once the request has a response, or its body slot leaves the
    /// table: from then on the request wants no more of the body, and a write
    /// waiting for room resolves `false`.
    answered: CancellationToken,
}

impl Source {
    pub(crate) fn length(&self) -> u64 {
        self.length
    }

    pub(crate) fn answered(&self) -> &CancellationToken {
        &self.answered
    }

    /// A body for one attempt at the request, or `None` once an earlier
    /// attempt took any of it, or one still holds it.
    pub(crate) fn body(self: &Arc<Self>) -> Option<StreamedBody> {
        let rx = self
            .rx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        Some(StreamedBody {
            source: self.clone(),
            rx: Some(rx),
            remaining: self.length,
            taken: false,
        })
    }

    /// Whether a new attempt could still take the body.
    #[cfg(test)]
    pub(crate) fn replayable(&self) -> bool {
        self.rx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }
}

/// One attempt's view of a [`Source`], as hyper reads it.
pub(crate) struct StreamedBody {
    source: Arc<Source>,
    rx: Option<mpsc::Receiver<Bytes>>,
    remaining: u64,
    /// Whether any chunk went to hyper. After that the body cannot be sent
    /// again, since the page will not write those bytes a second time.
    taken: bool,
}

impl Drop for StreamedBody {
    fn drop(&mut self) {
        if !self.taken {
            if let Some(rx) = self.rx.take() {
                *self
                    .source
                    .rx
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(rx);
            }
        }
    }
}

impl HttpBody for StreamedBody {
    type Data = Bytes;
    type Error = Ended;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Ended>>> {
        let this = self.get_mut();
        if this.remaining == 0 {
            return Poll::Ready(None);
        }
        let Some(rx) = this.rx.as_mut() else {
            return Poll::Ready(Some(Err(Ended)));
        };
        match ready!(rx.poll_recv(cx)) {
            // `write_body` refuses a chunk past the declared length, so this
            // only guards against a mistake there.
            Some(chunk) if chunk.len() as u64 > this.remaining => Poll::Ready(Some(Err(Ended))),
            Some(chunk) => {
                this.taken = true;
                this.remaining -= chunk.len() as u64;
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
            // The page's end went away short of the length: a cancel, the
            // webview going, or a response that ended the request. Failing
            // the body makes hyper abandon the request rather than send it
            // short of its `Content-Length`.
            None => Poll::Ready(Some(Err(Ended))),
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

/// The page stopped writing before the body reached its declared length.
#[derive(Debug)]
pub(crate) struct Ended;

impl fmt::Display for Ended {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the request body ended before its declared length")
    }
}

impl StdError for Ended {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::poll_fn;

    async fn next(body: &mut StreamedBody) -> Option<Result<Bytes, Ended>> {
        let frame = poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await?;
        Some(frame.map(|frame| frame.into_data().unwrap()))
    }

    #[tokio::test]
    async fn yields_what_was_written_then_ends_at_the_length() {
        let (tx, source) = channel(5);
        let mut body = source.body().unwrap();
        assert_eq!(body.size_hint().exact(), Some(5));
        tx.send(Bytes::from_static(b"abc")).await.unwrap();
        assert_eq!(next(&mut body).await.unwrap().unwrap(), "abc");
        tx.send(Bytes::from_static(b"de")).await.unwrap();
        assert_eq!(next(&mut body).await.unwrap().unwrap(), "de");
        assert!(body.is_end_stream());
        assert!(next(&mut body).await.is_none());
    }

    #[tokio::test]
    async fn a_writer_that_goes_away_early_fails_the_body() {
        let (tx, source) = channel(5);
        let mut body = source.body().unwrap();
        tx.send(Bytes::from_static(b"abc")).await.unwrap();
        drop(tx);
        assert!(next(&mut body).await.unwrap().is_ok());
        assert!(next(&mut body).await.unwrap().is_err());
    }

    #[tokio::test]
    async fn an_attempt_that_took_nothing_hands_the_body_back() {
        let (tx, source) = channel(3);
        let body = source.body().unwrap();
        // One attempt at a time.
        assert!(source.body().is_none());
        drop(body);
        assert!(source.replayable());

        let mut body = source.body().unwrap();
        tx.send(Bytes::from_static(b"abc")).await.unwrap();
        next(&mut body).await.unwrap().unwrap();
        drop(body);
        assert!(!source.replayable());
        assert!(source.body().is_none());
    }
}
