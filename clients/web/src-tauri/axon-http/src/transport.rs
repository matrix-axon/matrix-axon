//! The request table and its lifecycle (ADR 0127 §§ 2, 6, 7), with the body
//! slots of chunked request bodies (ADR 0149 § 3), independent of Tauri so it
//! can be tested against a real server without a webview.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant};

use hyper::body::Bytes;
use reqwest::header::{self, HeaderMap};
use reqwest::{Method, StatusCode, Url};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::chunked::{self, Source, StreamedBody};
use crate::client::{self, ClientOptions, Counters, Stats};
use crate::error::{
    classify_body, classify_send, is_protocol_nack, is_requeue, is_reset_failure, Kind,
    TransportError,
};

/// How soon after sending a `reset` still reads as the stale-connection race
/// rather than network trouble (ADR 0127 § 7).
const FAST_RESET_WINDOW: Duration = Duration::from_secs(1);

/// How long a cancel for a request that has not been sent yet is remembered.
/// The binding cancels only requests it has sent, so a cancel normally finds
/// its entry; this covers the IPC delivering the cancel first, and bounds the
/// one left behind when a cancel races a request that just finished.
const EARLY_CANCEL_TTL: Duration = Duration::from_secs(30);

const MAX_REDIRECTS: usize = 10;

/// The most body slots one webview may have open at once (ADR 0149 § 3). A
/// batch's attachments go out one after another, so a page has one or two.
const MAX_BODIES_PER_WEBVIEW: usize = 8;

/// How long a body slot waits for the `send` that claims it. The binding
/// sends straight after `open_body` resolves, so only a page that lost track
/// of the request leaves one this long.
const UNCLAIMED_BODY_TTL: Duration = Duration::from_secs(30);

/// How long a retry waits for a failed attempt to let go of a chunked body
/// ([`Source::reclaim`]). hyper drops it as soon as its task that writes the
/// body sees the stream end, normally well within a millisecond. This bounds
/// only a case where that never happens, which then fails as it would have
/// with no retry.
const REPLAY_WAIT: Duration = Duration::from_secs(1);

/// A backstop on the requeues for one request, across its retries
/// ([`Transport::execute`]). With [`requeue_pause`] between them, it is well
/// past any caller's deadline.
const MAX_REQUEUES: usize = 64;

/// The pause before a request's second requeue, doubling for each after it.
const REQUEUE_PAUSE: Duration = Duration::from_millis(50);
const MAX_REQUEUE_PAUSE: Duration = Duration::from_secs(2);

/// How long a request waits before it is sent again for the `n`th time.
///
/// The first goes at once: the attempt it waited behind was most often
/// cancelled by its own caller, as a room switch does, and the network is
/// fine. Each round is one connection attempt, since the waiters line up
/// behind whichever of them starts the next. But a request still requeueing
/// has seen attempts end without a connection over and over, as on a network
/// that resets every new connection, and sending it straight back would turn
/// those rounds into a stream of attempts.
pub(crate) fn requeue_pause(n: usize) -> Duration {
    match n {
        0 | 1 => Duration::ZERO,
        n => REQUEUE_PAUSE
            .saturating_mul(1 << (n - 2).min(16))
            .min(MAX_REQUEUE_PAUSE),
    }
}

/// A request's place in the table: the webview it came from and the id the
/// JavaScript side chose for it.
pub(crate) type Key = (String, u64);

/// A request as the caller sent it, or (with a [`Payload`] body) one hop of
/// it.
pub(crate) struct Outgoing<B = Vec<u8>> {
    pub(crate) method: Method,
    pub(crate) url: Url,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Option<B>,
}

/// A request body as the transport sends it.
#[derive(Clone)]
pub(crate) enum Payload {
    /// The whole body, from one invoke. `Bytes`, so a retry or a `307` sends
    /// it again without a copy.
    Bytes(Bytes),
    /// A body the page writes in chunks (ADR 0149), which can be sent again
    /// only while no attempt has taken any of it.
    Streamed(Arc<Source>),
}

/// What `send` resolves with once the response headers arrive.
#[derive(Debug, Serialize)]
pub struct Head {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub url: String,
    /// `h2` or `http/1.1`, recorded on `api` traces (ADR 0127 § 5).
    pub version: &'static str,
    /// `false` when the response is known to be empty and so was never
    /// stored: the caller builds a null-body `Response` and never calls
    /// `read_body` for it.
    pub body: bool,
}

struct Entry {
    /// Which registration under its key this is. A cancel frees the key at
    /// once, so the task that registered it can wake to find the key taken by
    /// a newer request, which it must leave alone.
    generation: u64,
    /// The clients the request went out on. A `reset` replaces the current
    /// ones, and these live until their last entry leaves.
    _clients: Clients,
    cancel: CancellationToken,
    body: Body,
}

enum Body {
    /// Headers have not arrived. The send task holds the request.
    Pending,
    Ready(reqwest::Response),
    /// A `read_body` holds the response until its chunk arrives.
    Reading,
}

impl Drop for Entry {
    /// Leaving the table by any route stops whatever task still holds the
    /// request or its body. On HTTP/2 that resets only this stream.
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// A body the page writes in chunks (ADR 0149 § 3), from `open_body` until
/// the request it belongs to has an outcome, or leaves the table.
struct Slot {
    generation: u64,
    opened: Instant,
    length: u64,
    /// Until `send` claims the slot.
    source: Option<Arc<Source>>,
    /// The page's end of the body, until the last chunk is written.
    sender: Option<mpsc::Sender<Bytes>>,
    written: u64,
    /// A `write_body` is waiting for room. The binding writes one chunk at a
    /// time, so a second one is a mistake, and would race the first's order.
    writing: bool,
    /// The source's [`Source::answered`].
    answered: CancellationToken,
}

impl Drop for Slot {
    /// A write still waiting for room resolves `false`, and the request's body
    /// ends short of its length, which abandons the request.
    fn drop(&mut self) {
        self.answered.cancel();
    }
}

#[derive(Default)]
struct Table {
    entries: HashMap<Key, Entry>,
    bodies: HashMap<Key, Slot>,
    early_cancels: HashMap<Key, Instant>,
    generations: u64,
}

impl Table {
    /// The entry under `key`, if it is still registration `generation`.
    fn entry(&mut self, key: &Key, generation: u64) -> Option<&mut Entry> {
        self.entries
            .get_mut(key)
            .filter(|entry| entry.generation == generation)
    }

    fn remove(&mut self, key: &Key, generation: u64) {
        if self.entry(key, generation).is_some() {
            self.entries.remove(key);
        }
    }

    fn prune_early_cancels(&mut self, now: Instant) {
        self.early_cancels
            .retain(|_, at| now.duration_since(*at) < EARLY_CANCEL_TTL);
    }

    /// The body slot under `key`, if it is still registration `generation`.
    fn slot(&mut self, key: &Key, generation: u64) -> Option<&mut Slot> {
        self.bodies
            .get_mut(key)
            .filter(|slot| slot.generation == generation)
    }

    fn remove_slot(&mut self, key: &Key, generation: u64) {
        if self.slot(key, generation).is_some() {
            self.bodies.remove(key);
        }
    }

    /// Drop the slots no `send` claimed in time (ADR 0149 § 3).
    fn prune_bodies(&mut self, now: Instant) {
        self.bodies.retain(|_, slot| {
            slot.source.is_none() || now.duration_since(slot.opened) < UNCLAIMED_BODY_TTL
        });
    }

    /// Entries, and body slots not yet claimed: a claimed slot's request is
    /// an entry already.
    fn live(&self) -> usize {
        self.entries.len()
            + self
                .bodies
                .values()
                .filter(|slot| slot.source.is_some())
                .count()
    }
}

/// The two clients a `reset` replaces together.
///
/// `negotiated` offers HTTP/2 and HTTP/1.1 by ALPN, so it cannot know a server
/// speaks HTTP/2 until a handshake finishes, and a burst of requests to a cold
/// pool opens a connection for each (hyper-util keeps the first to negotiate
/// `h2` and discards the rest). `h2` speaks only HTTP/2, which lets hyper-util
/// hold every request in a burst behind the first connection. Origins move to
/// it once they have answered over HTTP/2.
///
/// Neither follows redirects: the transport does, so that each hop goes out
/// on the client its own origin calls for.
#[derive(Clone)]
struct Clients {
    negotiated: reqwest::Client,
    h2: reqwest::Client,
}

pub struct Transport {
    options: ClientOptions,
    counters: Arc<Counters>,
    current: RwLock<Clients>,
    /// Origins known to speak HTTP/2, as `https://host:port`. A property of
    /// the server rather than of a connection, so it outlives a `reset`, and
    /// with a store, a relaunch.
    /// Shared with the store's writes, which run on the blocking pool.
    h2_origins: Arc<Mutex<HashSet<String>>>,
    store: Option<Arc<OriginStore>>,
    /// When a request on the HTTP/2-only client last failed in a way that
    /// might mean the server stopped offering HTTP/2, per origin, until a
    /// response or a second such failure settles it ([`Self::forgets`]).
    h2_strikes: Mutex<HashMap<String, Instant>>,
    table: Mutex<Table>,
}

/// What a failure on the HTTP/2-only client says about whether its origin
/// still speaks HTTP/2.
enum Evidence {
    /// Nothing: it came before any connection, or from the caller.
    None,
    /// The server refused an offer of `h2` alone.
    Conclusive,
    /// Something went wrong on a connection, which a server that stopped
    /// offering HTTP/2 causes and so does a network handoff.
    Strike,
}

impl Evidence {
    fn of(err: &TransportError) -> Self {
        match err.kind {
            // A failure before a connection existed says nothing about the
            // server, and on a network dropping new connections, forgetting
            // would bring back the burst this client avoids. A reset while
            // connecting is one of those.
            Kind::Cancelled | Kind::ConnectTimeout | Kind::Refused | Kind::Dns => Self::None,
            Kind::Reset if err.connecting => Self::None,
            Kind::Tls if err.detail.as_deref() == Some("NoApplicationProtocol") => Self::Conclusive,
            // A server that ignores the ALPN offer answers the HTTP/2 preface
            // with an HTTP/1.1 error, which looks like a reset. Other TLS
            // failures, a captive portal's certificate among them, say no
            // more than a reset does.
            _ => Self::Strike,
        }
    }
}

/// Where the origins known to speak HTTP/2 are kept between launches.
///
/// Without it, every launch is a first contact: the first request negotiates
/// on one connection, and the HTTP/2-only client then needs a second one,
/// straight after the launch burst. On a network that drops new connections
/// that second one is the likeliest to be dropped, and everything waits behind
/// it. Kept, a launch goes straight to the HTTP/2-only client and one
/// connection, and only the first launch against a server pays for two.
///
/// It holds origins only: the server the person signed in to, nothing more.
/// A cache, so losing it costs one extra connection and nothing else.
struct OriginStore {
    path: PathBuf,
    /// Held across a snapshot and its write. Every change schedules a write
    /// after it is made, and each write snapshots under this lock, so the last
    /// write to run holds the latest state whatever order they run in.
    writing: Mutex<()>,
}

#[derive(Default, Serialize, Deserialize)]
struct StoredOrigins {
    version: u32,
    h2: Vec<String>,
}

const STORED_ORIGINS_VERSION: u32 = 1;

/// A bound on what is read back, against a file that is not ours.
const MAX_STORED_ORIGINS: usize = 64;

impl OriginStore {
    /// The origins stored, keeping only well-formed `https` ones. A missing
    /// or unreadable file is an empty store.
    fn load(&self) -> HashSet<String> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return HashSet::new();
        };
        let Ok(stored) = serde_json::from_str::<StoredOrigins>(&text) else {
            return HashSet::new();
        };
        if stored.version != STORED_ORIGINS_VERSION {
            return HashSet::new();
        }
        stored
            .h2
            .into_iter()
            .filter(|origin| {
                Url::parse(origin).is_ok_and(|url| {
                    url.scheme() == "https" && url.origin().ascii_serialization() == *origin
                })
            })
            .take(MAX_STORED_ORIGINS)
            .collect()
    }

    /// Replace the file with `origins`, through a rename so a reader never
    /// sees half of it. A failure is ignored: the store is only a cache.
    /// Blocking: called only from the blocking pool.
    fn save(&self, origins: &HashSet<String>) {
        let mut h2: Vec<String> = origins.iter().cloned().collect();
        h2.sort();
        h2.truncate(MAX_STORED_ORIGINS);
        let stored = StoredOrigins {
            version: STORED_ORIGINS_VERSION,
            h2,
        };
        let Ok(text) = serde_json::to_string(&stored) else {
            return;
        };
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let partial = self.path.with_extension("partial");
        if std::fs::write(&partial, text).is_ok() {
            let _ = std::fs::rename(&partial, &self.path);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Transport {
    /// A transport that remembers nothing between launches.
    #[cfg(test)]
    pub(crate) fn new(options: ClientOptions) -> reqwest::Result<Self> {
        Self::with_store(options, None)
    }

    /// A transport that keeps the origins it learns speak HTTP/2 in the file
    /// at `store`, and starts from the ones already there.
    pub(crate) fn with_store(
        options: ClientOptions,
        store: Option<PathBuf>,
    ) -> reqwest::Result<Self> {
        let counters = Arc::new(Counters::default());
        let clients = Self::build(&options, &counters)?;
        let store = store.map(|path| {
            Arc::new(OriginStore {
                path,
                writing: Mutex::new(()),
            })
        });
        let h2_origins = store.as_deref().map(OriginStore::load).unwrap_or_default();
        Ok(Self {
            options,
            counters,
            current: RwLock::new(clients),
            h2_origins: Arc::new(Mutex::new(h2_origins)),
            store,
            h2_strikes: Mutex::new(HashMap::new()),
            table: Mutex::new(Table::default()),
        })
    }

    /// Write the known origins to the store, if there is one, on the
    /// blocking pool: a request that just learned or forgot an origin goes on
    /// without waiting for the disk, and a slow write blocks no async worker.
    /// Only a change writes, so a burst of failures writes once.
    fn persist_origins(&self) {
        let Some(store) = &self.store else {
            return;
        };
        let (store, origins) = (store.clone(), self.h2_origins.clone());
        tokio::task::spawn_blocking(move || {
            let _writing = lock(&store.writing);
            let snapshot = lock(&origins).clone();
            store.save(&snapshot);
        });
    }

    fn build(options: &ClientOptions, counters: &Arc<Counters>) -> reqwest::Result<Clients> {
        Ok(Clients {
            negotiated: client::build(options, counters, false)?,
            h2: client::build(options, counters, true)?,
        })
    }

    fn current(&self) -> Clients {
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Send a request and wait for its headers.
    pub(crate) async fn send(&self, key: Key, outgoing: Outgoing) -> Result<Head, TransportError> {
        self.send_with(key, outgoing, None).await
    }

    /// Send a request whose body of `length` bytes the page writes in chunks
    /// to the slot `open_body` reserved under the same key (ADR 0149 § 3).
    pub(crate) async fn send_streamed(
        &self,
        key: Key,
        outgoing: Outgoing,
        length: u64,
    ) -> Result<Head, TransportError> {
        self.send_with(key, outgoing, Some(length)).await
    }

    async fn send_with(
        &self,
        key: Key,
        outgoing: Outgoing,
        streamed: Option<u64>,
    ) -> Result<Head, TransportError> {
        let Outgoing {
            method,
            url,
            headers,
            body,
        } = outgoing;
        let clients = self.current();
        let cancel = CancellationToken::new();
        let (generation, payload, slot) = {
            let mut table = lock(&self.table);
            let now = Instant::now();
            table.prune_early_cancels(now);
            table.prune_bodies(now);
            if table.early_cancels.remove(&key).is_some() {
                return Err(TransportError::new(Kind::Cancelled));
            }
            if table.entries.contains_key(&key) {
                return Err(TransportError::new(Kind::Other));
            }
            // Claim the slot. A body in the payload as well, a length that is
            // not the one reserved, or no slot (never opened, cancelled, or
            // dropped unclaimed) is a page that lost track of the request.
            let (payload, slot) = match (streamed, body) {
                (None, body) => (body.map(|body| Payload::Bytes(body.into())), None),
                (Some(length), None) => {
                    let claimed = table.bodies.get_mut(&key).and_then(|slot| {
                        if slot.length != length {
                            return None;
                        }
                        Some((slot.source.take()?, slot.generation))
                    });
                    let Some((source, slot)) = claimed else {
                        return Err(TransportError::new(Kind::Other));
                    };
                    (Some(Payload::Streamed(source)), Some(slot))
                }
                (Some(_), Some(_)) => return Err(TransportError::new(Kind::Other)),
            };
            if !is_http(&url) {
                if let Some(slot) = slot {
                    table.remove_slot(&key, slot);
                }
                return Err(TransportError::new(Kind::Scope));
            }
            table.generations += 1;
            let generation = table.generations;
            table.entries.insert(
                key.clone(),
                Entry {
                    generation,
                    _clients: clients.clone(),
                    cancel: cancel.clone(),
                    body: Body::Pending,
                },
            );
            (generation, payload, slot)
        };
        let outgoing = Outgoing {
            method: method.clone(),
            url,
            headers,
            body: payload,
        };

        Counters::bump(&self.counters.requests_sent);
        let sent = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(TransportError::new(Kind::Cancelled)),
            sent = self.follow(&clients, outgoing) => sent,
        };

        let mut table = lock(&self.table);
        // The request has an outcome, so it wants no more of a chunked body.
        if let Some(slot) = slot {
            table.remove_slot(&key, slot);
        }
        let response = match sent {
            Ok(response) => response,
            Err(err) => {
                table.remove(&key, generation);
                return Err(err);
            }
        };
        let Some(entry) = table.entry(&key, generation) else {
            // Cancelled between the response arriving and this lock.
            return Err(TransportError::new(Kind::Cancelled));
        };
        let head = head_of(&response, &method);
        if head.body {
            entry.body = Body::Ready(response);
        } else {
            table.entries.remove(&key);
        }
        Ok(head)
    }

    /// One request on the current clients, outside the table: no id, no
    /// cancel, no redirects followed. A redirect comes back as the response
    /// it is. For the `axon-media` scheme (ADR 0139 § 7), whose handler reads
    /// the body itself and whose reach must stop at the URL it built.
    pub(crate) async fn send_once(
        &self,
        outgoing: Outgoing,
    ) -> Result<reqwest::Response, TransportError> {
        if !is_http(&outgoing.url) {
            return Err(TransportError::new(Kind::Scope));
        }
        let clients = self.current();
        Counters::bump(&self.counters.requests_sent);
        let Outgoing {
            method,
            url,
            headers,
            body,
        } = outgoing;
        let request = Outgoing {
            method,
            url,
            headers,
            body: body.map(|body| Payload::Bytes(body.into())),
        };
        self.hop(&clients, &request).await
    }

    /// One logical request, following redirects with `fetch`'s rules, as
    /// reqwest's own redirect handling applies them:
    ///
    /// - A `301` or `302` turns a `POST` into a `GET`, and a `303` turns
    ///   anything but `HEAD` into one. Either way the body and the headers
    ///   that describe it go. A `307` or `308` sends the same request again.
    /// - A hop to another origin loses `Authorization`, `Cookie` and
    ///   `Proxy-Authorization` for the rest of the chain, and its `Origin`
    ///   becomes `null` (fetch's tainted origin). Other headers carry on, as
    ///   in `fetch`.
    /// - A `Location` that is missing or will not parse ends the chain with
    ///   the redirect response itself. One that leaves `http` and `https`
    ///   fails as `scope`, and an eleventh hop as `TooManyRedirects`.
    ///
    /// Unlike reqwest, no hop gets a `Referer`: reqwest's carries the previous
    /// URL whole, query included, to whichever host comes next.
    ///
    /// A chunked body cannot be sent a second time (ADR 0149 § 7), so a `307`
    /// or `308` for one fails as `StreamedRedirect`, and so does a `301` or
    /// `302` that keeps the method.
    async fn follow(
        &self,
        clients: &Clients,
        outgoing: Outgoing<Payload>,
    ) -> Result<reqwest::Response, TransportError> {
        let Outgoing {
            mut method,
            mut url,
            mut headers,
            mut body,
        } = outgoing;
        let mut redirects = 0;
        loop {
            let request = Outgoing {
                method: method.clone(),
                url: url.clone(),
                headers: headers.clone(),
                body: body.clone(),
            };
            let response = self.hop(clients, &request).await?;
            if let Some(Payload::Streamed(source)) = &body {
                // Whatever comes next, this request wants no more of the
                // body: a redirect drops it or fails, and anything else is
                // the outcome. A page still writing stops at its next write.
                source.answered().cancel();
            }
            let status = response.status();
            if !matches!(
                status,
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::SEE_OTHER
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            ) {
                return Ok(response);
            }
            let Some(next) = response
                .headers()
                .get(header::LOCATION)
                .and_then(|location| location.to_str().ok())
                .and_then(|location| url.join(location).ok())
            else {
                return Ok(response);
            };
            if !is_http(&next) {
                return Err(TransportError::new(Kind::Scope));
            }
            if redirects == MAX_REDIRECTS {
                return Err(TransportError::with(Kind::Other, "TooManyRedirects"));
            }
            redirects += 1;

            let rewrite = match status {
                StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND => method == Method::POST,
                StatusCode::SEE_OTHER => true,
                _ => false,
            };
            if !rewrite && matches!(body, Some(Payload::Streamed(_))) {
                return Err(TransportError::with(Kind::Other, "StreamedRedirect"));
            }
            if rewrite {
                if method != Method::HEAD {
                    method = Method::GET;
                }
                body = None;
                for name in [
                    header::CONTENT_TYPE,
                    header::CONTENT_LENGTH,
                    header::CONTENT_ENCODING,
                    header::TRANSFER_ENCODING,
                ] {
                    headers.remove(name);
                }
            }
            if next.origin() != url.origin() {
                for name in [
                    header::AUTHORIZATION,
                    header::COOKIE,
                    header::PROXY_AUTHORIZATION,
                ] {
                    headers.remove(name);
                }
                if headers.contains_key(header::ORIGIN) {
                    headers.insert(header::ORIGIN, header::HeaderValue::from_static("null"));
                }
            }
            url = next;
        }
    }

    /// One hop, on the client its origin calls for, keeping what the
    /// transport knows about that origin up to date.
    async fn hop(
        &self,
        clients: &Clients,
        request: &Outgoing<Payload>,
    ) -> Result<reqwest::Response, TransportError> {
        let origin =
            (request.url.scheme() == "https").then(|| request.url.origin().ascii_serialization());
        let via_h2 = origin
            .as_ref()
            .is_some_and(|origin| lock(&self.h2_origins).contains(origin));
        let client = if via_h2 {
            &clients.h2
        } else {
            &clients.negotiated
        };
        let sent_at = Instant::now();
        let sent = self.dispatch(client, request).await;
        if let Some(origin) = origin {
            match &sent {
                Ok(_) if via_h2 => {
                    lock(&self.h2_strikes).remove(&origin);
                }
                Ok(response)
                    if response.version() == reqwest::Version::HTTP_2
                        && lock(&self.h2_origins).insert(origin.clone()) =>
                {
                    self.persist_origins();
                }
                Err(err) if via_h2 && self.forgets(&origin, err, sent_at) => {
                    self.persist_origins();
                }
                _ => {}
            }
        }
        sent
    }

    /// Whether `err`, from a request on the HTTP/2-only client that went out
    /// at `sent_at`, sends `origin` back to negotiating, in case the server
    /// stopped offering HTTP/2.
    ///
    /// A strike alone does not. Every request on a connection a handoff ends
    /// fails with it, all sent before the first of them failed, so they count
    /// once. A request sent after that goes out on a new connection, since
    /// `hyper` drops one that errored. If it gets a response, the strike is
    /// cleared; if it fails too, the server is the likelier cause. Forgetting
    /// on the first would send the next room's burst of requests through the
    /// negotiating client, one new connection each.
    fn forgets(&self, origin: &str, err: &TransportError, sent_at: Instant) -> bool {
        match Evidence::of(err) {
            Evidence::None => return false,
            Evidence::Conclusive => {}
            Evidence::Strike => {
                let mut strikes = lock(&self.h2_strikes);
                match strikes.get(origin) {
                    Some(&first) if sent_at > first => {}
                    Some(_) => return false,
                    None => {
                        strikes.insert(origin.to_owned(), Instant::now());
                        return false;
                    }
                }
            }
        }
        lock(&self.h2_strikes).remove(origin);
        lock(&self.h2_origins).remove(origin)
    }

    /// One hop, retried at most once (ADR 0127 § 7), and counted where the
    /// retry is sent:
    ///
    /// - HTTP/2 `REFUSED_STREAM` or a graceful `GOAWAY`, for any method: the
    ///   server did not process the stream.
    /// - A `GET` or `HEAD` reset within [`FAST_RESET_WINDOW`] of being sent.
    ///   That is a pooled connection the server closed just as the request
    ///   left. `hyper` drops a connection that errored, so the retry goes out
    ///   on another one.
    ///
    /// A request that never left is a different matter (see [`Self::execute`]).
    ///
    /// Each attempt is built afresh from `request`. A whole body always can
    /// be; a chunked one only while no attempt has taken any of it (ADR 0149
    /// § 7), so a refusal after the first chunk went fails. On HTTP/2 a
    /// refused attempt's body is dropped by hyper's own task that writes it,
    /// which can run after the error reaches here, so the retry waits up to
    /// [`REPLAY_WAIT`] for it.
    async fn dispatch(
        &self,
        client: &reqwest::Client,
        request: &Outgoing<Payload>,
    ) -> Result<reqwest::Response, TransportError> {
        let first = request
            .build(client)?
            .ok_or_else(|| TransportError::new(Kind::Other))?;
        let idempotent = matches!(request.method, Method::GET | Method::HEAD);
        // One budget for the request, so a retry does not start it over.
        let mut requeues = 0;
        let (result, sent_at) = self.execute(client, request, first, &mut requeues).await;
        let result = match result {
            Err(err) if is_protocol_nack(&err) => match request.replay(client).await {
                Some(again) => {
                    Counters::bump(&self.counters.nack_retries);
                    self.execute(client, request, again, &mut requeues).await.0
                }
                None => Err(err),
            },
            Err(err)
                if idempotent
                    && sent_at.elapsed() < FAST_RESET_WINDOW
                    && is_reset_failure(&err) =>
            {
                match request.replay(client).await {
                    Some(again) => {
                        Counters::bump(&self.counters.fast_reset_retries);
                        self.execute(client, request, again, &mut requeues).await.0
                    }
                    None => Err(err),
                }
            }
            result => result,
        };
        result.map_err(|err| classify_send(&err))
    }

    /// `request` on `client`, sent again for as long as it keeps losing the
    /// connection attempt it waited behind before anything was written
    /// ([`is_requeue`]). One of the requests sent again starts the next
    /// attempt, and the rest wait behind that one, after [`requeue_pause`]
    /// from the second time on. What bounds the wait is the caller's own
    /// deadline, which cancels the whole send, with `requeues` across the
    /// request's retries as a backstop.
    ///
    /// Also returns when the request last went out, for the fast-reset window.
    async fn execute(
        &self,
        client: &reqwest::Client,
        outgoing: &Outgoing<Payload>,
        mut request: reqwest::Request,
        requeues: &mut usize,
    ) -> (reqwest::Result<reqwest::Response>, Instant) {
        loop {
            let sent_at = Instant::now();
            match client.execute(request).await {
                Err(err) if *requeues < MAX_REQUEUES && is_requeue(&err) => {
                    // Nothing was written, so even a chunked body is whole.
                    let Some(again) = outgoing.replay(client).await else {
                        return (Err(err), sent_at);
                    };
                    *requeues += 1;
                    Counters::bump(&self.counters.requeues);
                    tokio::time::sleep(requeue_pause(*requeues)).await;
                    request = again;
                }
                result => return (result, sent_at),
            }
        }
    }

    /// The next chunk of a body, or `None` at its end. The entry leaves the
    /// table at the end, on an error, and on a cancel.
    pub(crate) async fn read_body(&self, key: &Key) -> Result<Option<Vec<u8>>, TransportError> {
        let (mut response, cancel, generation) = {
            let mut table = lock(&self.table);
            let Some(entry) = table.entries.get_mut(key) else {
                return Err(TransportError::new(Kind::Cancelled));
            };
            match std::mem::replace(&mut entry.body, Body::Reading) {
                Body::Ready(response) => (response, entry.cancel.clone(), entry.generation),
                // A read while another is outstanding, or before headers:
                // the binding pulls one chunk at a time, after `send`.
                other => {
                    entry.body = other;
                    return Err(TransportError::new(Kind::Other));
                }
            }
        };

        let chunk = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(TransportError::new(Kind::Cancelled)),
            chunk = response.chunk() => chunk,
        };

        let mut table = lock(&self.table);
        match chunk {
            Ok(Some(bytes)) => {
                if let Some(entry) = table.entry(key, generation) {
                    entry.body = Body::Ready(response);
                }
                Ok(Some(bytes.to_vec()))
            }
            Ok(None) => {
                table.remove(key, generation);
                Ok(None)
            }
            Err(err) => {
                table.remove(key, generation);
                Err(classify_body(&err))
            }
        }
    }

    /// Reserve a body of `length` bytes for request `key`, which the page
    /// then sends with [`Self::send_streamed`] and writes with
    /// [`Self::write_body`] (ADR 0149 § 3).
    pub(crate) fn open_body(&self, key: Key, length: u64) -> Result<(), TransportError> {
        // `length` is a bound and a `Content-Length`, never an allocation.
        if length == 0 || length > chunked::MAX_LENGTH {
            return Err(TransportError::new(Kind::Other));
        }
        let mut table = lock(&self.table);
        let now = Instant::now();
        table.prune_early_cancels(now);
        table.prune_bodies(now);
        if table.early_cancels.remove(&key).is_some() {
            return Err(TransportError::new(Kind::Cancelled));
        }
        if table.entries.contains_key(&key) || table.bodies.contains_key(&key) {
            return Err(TransportError::new(Kind::Other));
        }
        let open = table
            .bodies
            .keys()
            .filter(|(owner, _)| *owner == key.0)
            .count();
        if open >= MAX_BODIES_PER_WEBVIEW {
            return Err(TransportError::with(Kind::Other, "TooManyBodies"));
        }
        let (sender, source) = chunked::channel(length);
        table.generations += 1;
        let slot = Slot {
            generation: table.generations,
            opened: now,
            length,
            answered: source.answered().clone(),
            source: Some(source),
            sender: Some(sender),
            written: 0,
            writing: false,
        };
        table.bodies.insert(key, slot);
        Ok(())
    }

    /// Hand the next chunk of `key`'s body over, waiting while the body
    /// already holds one (ADR 0149 § 3).
    ///
    /// `true` once the body has accepted it. `false` when the request wants no
    /// more of it: it has a response, failed, or was cancelled, and its `send`
    /// carries the outcome. A chunk past the declared length, or a write while
    /// another is waiting, fails as `other`.
    pub(crate) async fn write_body(&self, key: &Key, chunk: Bytes) -> Result<bool, TransportError> {
        let (sender, answered, generation) = {
            let mut table = lock(&self.table);
            table.prune_bodies(Instant::now());
            let Some(slot) = table.bodies.get_mut(key) else {
                return Ok(false);
            };
            if slot.writing || chunk.len() as u64 > slot.length - slot.written {
                return Err(TransportError::new(Kind::Other));
            }
            if chunk.is_empty() {
                return Ok(true);
            }
            let Some(sender) = slot.sender.clone() else {
                return Err(TransportError::new(Kind::Other));
            };
            slot.written += chunk.len() as u64;
            if slot.written == slot.length {
                // The last chunk: once it is in, the body has ended.
                slot.sender = None;
            }
            slot.writing = true;
            (sender, slot.answered.clone(), slot.generation)
        };
        let accepted = tokio::select! {
            biased;
            () = answered.cancelled() => false,
            sent = sender.send(chunk) => sent.is_ok(),
        };
        drop(sender);
        if let Some(slot) = lock(&self.table).slot(key, generation) {
            slot.writing = false;
        }
        Ok(accepted)
    }

    /// Abort a request at any stage. A cancel that arrives before its `send`
    /// is remembered, and that `send` fails as cancelled without going out.
    /// A body slot goes with it.
    pub(crate) fn cancel(&self, key: Key) {
        let mut table = lock(&self.table);
        let entry = table.entries.remove(&key);
        let slot = table.bodies.remove(&key);
        if entry.is_some() || slot.is_some() {
            return;
        }
        let now = Instant::now();
        table.prune_early_cancels(now);
        table.early_cancels.insert(key, now);
    }

    /// Release a response whose body the caller will not read.
    pub(crate) fn drop_body(&self, key: &Key) {
        lock(&self.table).entries.remove(key);
    }

    /// Swap in a freshly built client. Requests in flight finish on the one
    /// they were sent on (ADR 0127 § 6).
    pub(crate) fn reset(&self) -> Result<(), TransportError> {
        let clients = Self::build(&self.options, &self.counters)
            .map_err(|_| TransportError::new(Kind::Other))?;
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = clients;
        Counters::bump(&self.counters.resets);
        Ok(())
    }

    pub(crate) fn stats(&self) -> Stats {
        let live = {
            let mut table = lock(&self.table);
            table.prune_bodies(Instant::now());
            table.live()
        };
        self.counters.snapshot(live)
    }

    /// The webview went away: whatever it still had in flight is cancelled.
    pub(crate) fn forget_webview(&self, label: &str) {
        let mut table = lock(&self.table);
        table.entries.retain(|(owner, _), _| owner != label);
        table.bodies.retain(|(owner, _), _| owner != label);
        table.early_cancels.retain(|(owner, _), _| owner != label);
    }
}

#[cfg(test)]
impl Transport {
    fn origin(url: &str) -> String {
        Url::parse(url).unwrap().origin().ascii_serialization()
    }

    pub(crate) fn knows_h2(&self, url: &str) -> bool {
        lock(&self.h2_origins).contains(&Self::origin(url))
    }

    pub(crate) fn learn_h2(&self, url: &str) {
        lock(&self.h2_origins).insert(Self::origin(url));
    }

    /// Make every remembered early cancel `by` older.
    pub(crate) fn age_early_cancels(&self, by: Duration) {
        for at in lock(&self.table).early_cancels.values_mut() {
            *at = at.checked_sub(by).unwrap();
        }
    }

    /// Make every body slot `by` older.
    pub(crate) fn age_bodies(&self, by: Duration) {
        for slot in lock(&self.table).bodies.values_mut() {
            slot.opened = slot.opened.checked_sub(by).unwrap();
        }
    }

    /// Body slots, claimed or not.
    pub(crate) fn open_bodies(&self) -> usize {
        lock(&self.table).bodies.len()
    }
}

fn is_http(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

impl Outgoing<Payload> {
    /// The first attempt at the request.
    fn build(&self, client: &reqwest::Client) -> Result<Option<reqwest::Request>, TransportError> {
        let streamed = match &self.body {
            Some(Payload::Streamed(source)) => match source.body() {
                Some(body) => Some(body),
                None => return Ok(None),
            },
            _ => None,
        };
        self.attempt(client, streamed).map(Some)
    }

    /// Another attempt at the request after one failed, if its body can
    /// still be sent whole: a chunked body once the failed attempt has let
    /// go of it, provided that attempt took none of it.
    async fn replay(&self, client: &reqwest::Client) -> Option<reqwest::Request> {
        let streamed = match &self.body {
            Some(Payload::Streamed(source)) => Some(source.reclaim(REPLAY_WAIT).await?),
            _ => None,
        };
        self.attempt(client, streamed).ok()
    }

    /// One attempt, with `streamed` as the body when the request's body is
    /// chunked.
    fn attempt(
        &self,
        client: &reqwest::Client,
        streamed: Option<StreamedBody>,
    ) -> Result<reqwest::Request, TransportError> {
        let method = self.method.clone();
        let mut headers = self.headers.clone();
        // https://fetch.spec.whatwg.org/#http-network-or-cache-fetch step 18,
        // which `tauri-plugin-http` also follows.
        if headers.contains_key(header::RANGE) {
            headers.insert(
                header::ACCEPT_ENCODING,
                header::HeaderValue::from_static("identity"),
            );
        }
        // A `POST` or `PUT` without a body still says `Content-Length: 0`, as
        // `fetch` does. hyper sends no length for an empty body, so it is set
        // here.
        if self.body.is_none() && matches!(method, Method::POST | Method::PUT) {
            headers.insert(
                header::CONTENT_LENGTH,
                header::HeaderValue::from_static("0"),
            );
        }
        let body = match &self.body {
            None => None,
            Some(Payload::Bytes(bytes)) => Some(reqwest::Body::from(bytes.clone())),
            Some(Payload::Streamed(source)) => {
                let Some(body) = streamed else {
                    return Err(TransportError::new(Kind::Other));
                };
                // hyper takes the length from the body's exact size hint as
                // well; set here so neither HTTP/1.1 nor HTTP/2 falls back to
                // a chunked or unsized body.
                headers.insert(header::CONTENT_LENGTH, source.length().into());
                Some(reqwest::Body::wrap(body))
            }
        };
        let mut builder = client.request(method, self.url.clone()).headers(headers);
        if let Some(body) = body {
            builder = builder.body(body);
        }
        builder
            .build()
            .map_err(|_| TransportError::new(Kind::Other))
    }
}

fn head_of(response: &reqwest::Response, method: &Method) -> Head {
    let status = response.status();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    let version = match response.version() {
        reqwest::Version::HTTP_2 => "h2",
        reqwest::Version::HTTP_3 => "h3",
        reqwest::Version::HTTP_10 => "http/1.0",
        reqwest::Version::HTTP_09 => "http/0.9",
        _ => "http/1.1",
    };
    Head {
        status: status.as_u16(),
        headers,
        url: response.url().to_string(),
        version,
        body: !known_empty(response, method),
    }
}

/// A response that cannot have a body, so it is never stored: a null-body
/// status, any response to `HEAD`, and `Content-Length: 0`.
fn known_empty(response: &reqwest::Response, method: &Method) -> bool {
    let null_body_status = matches!(
        response.status(),
        StatusCode::SWITCHING_PROTOCOLS
            | StatusCode::EARLY_HINTS
            | StatusCode::NO_CONTENT
            | StatusCode::RESET_CONTENT
            | StatusCode::NOT_MODIFIED
    );
    // The header, not `Response::content_length`: that is the body's size
    // hint, which hyper reports as zero for any response it knows is empty.
    let zero_length = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .is_some_and(|value| value.as_bytes() == b"0");
    null_body_status || zero_length || *method == Method::HEAD
}
