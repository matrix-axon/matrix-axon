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
//!
//! On HTTP/2 the attempt's body lives in hyper's own task that writes it, not
//! in the request's future, so it can still be held for a moment after the
//! request has failed. [`Source::reclaim`] waits for it to come back.

use std::error::Error as StdError;
use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{ready, Context, Poll};
use std::time::Duration;

use hyper::body::{Body as HttpBody, Bytes, Frame, SizeHint};
use tokio::sync::{mpsc, Notify};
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
        held: Mutex::new(Held::Here(rx)),
        returned: Notify::new(),
        answered: CancellationToken::new(),
    });
    (tx, source)
}

/// Where a body's receiving end is.
enum Held {
    /// With the source, for the next attempt to take.
    Here(mpsc::Receiver<Bytes>),
    /// With an attempt, which has not ended yet.
    Out,
    /// Gone for good: an attempt took a chunk of it.
    Spent,
}

pub(crate) struct Source {
    length: u64,
    held: Mutex<Held>,
    /// Signalled when an attempt lets go of the body, in either direction.
    returned: Notify,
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

    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A body for one attempt at the request, or `None` once an earlier
    /// attempt took any of it, or while one still holds it.
    pub(crate) fn body(self: &Arc<Self>) -> Option<StreamedBody> {
        let mut held = self.held();
        let Held::Here(_) = *held else {
            return None;
        };
        let Held::Here(rx) = std::mem::replace(&mut *held, Held::Out) else {
            unreachable!();
        };
        Some(StreamedBody {
            source: self.clone(),
            rx: Some(rx),
            remaining: self.length,
            taken: false,
        })
    }

    /// A body for another attempt, after one failed: waits up to `wait` for
    /// the failed attempt to let go of it. `None` if that attempt took any of
    /// it, or still holds it after `wait`.
    pub(crate) async fn reclaim(self: &Arc<Self>, wait: Duration) -> Option<StreamedBody> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            // Registered before the state is read, so a hand-back between the
            // two still wakes this.
            let returned = self.returned.notified();
            tokio::pin!(returned);
            returned.as_mut().enable();
            if !matches!(*self.held(), Held::Out) {
                return self.body();
            }
            tokio::time::timeout_at(deadline, returned).await.ok()?;
        }
    }

    /// Whether a new attempt could take the body now.
    #[cfg(test)]
    pub(crate) fn replayable(&self) -> bool {
        matches!(*self.held(), Held::Here(_))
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
        let rx = self.rx.take();
        *self.source.held() = match rx {
            Some(rx) if !self.taken => Held::Here(rx),
            _ => Held::Spent,
        };
        self.source.returned.notify_waiters();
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reclaim_waits_for_the_attempt_to_let_go() {
        let (_tx, source) = channel(3);
        let body = source.body().unwrap();
        let reclaiming = tokio::spawn({
            let source = source.clone();
            async move { source.reclaim(Duration::from_secs(10)).await.is_some() }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!reclaiming.is_finished());
        drop(body);
        assert!(reclaiming.await.unwrap());
    }

    #[tokio::test]
    async fn a_reclaim_gives_up_on_a_body_taken_or_still_held() {
        // Taken: answered as soon as the attempt lets go, not at the wait.
        let (tx, source) = channel(3);
        let mut body = source.body().unwrap();
        tx.send(Bytes::from_static(b"abc")).await.unwrap();
        next(&mut body).await.unwrap().unwrap();
        let reclaiming = tokio::spawn({
            let source = source.clone();
            async move { source.reclaim(Duration::from_secs(60)).await.is_none() }
        });
        tokio::task::yield_now().await;
        drop(body);
        let gave_up = tokio::time::timeout(Duration::from_secs(5), reclaiming);
        assert!(gave_up.await.unwrap().unwrap());

        // Still held when the wait runs out.
        let (_tx, source) = channel(3);
        let _body = source.body().unwrap();
        assert!(source.reclaim(Duration::from_millis(20)).await.is_none());
    }
}
