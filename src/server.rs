//! Le service HTTP : cinq opérations S3 (seau et objets, adressage par chemin) et le contrôle de santé.

use std::convert::Infallible;
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::{BodyExt, Either, Full};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::time::{Sleep, sleep, timeout};

use crate::config::Config;
use crate::journal;
use crate::seats::{Seat, Seats, Work};
use crate::sigv4::{AuthError, Verifier, percent_decode};
use crate::store::{Card, MAX_KEY, Store, StoreError};

/// Connexions ouvertes et transferts simultanés. Au-delà, une connexion inutile cède sa place, un
/// transfert attend.
const MAX_CONNECTIONS: usize = 512;
const MAX_TRANSFERS: usize = 64;
/// Un client muet, à la lecture comme à l'écriture, est coupé.
const IDLE: Duration = Duration::from_secs(30);
/// Durée de validité d'un contrôle de santé : il écrit sur le disque, et n'importe qui peut le demander.
const HEALTH_TTL: Duration = Duration::from_secs(1);
/// Longueur du chemin gardée au journal.
const MAX_LOGGED_PATH: usize = 512;
/// Délai laissé aux transferts en cours à l'arrêt du service.
const DRAIN: Duration = Duration::from_secs(8);

pub struct App {
    config: Config,
    store: Store,
    transfers: Arc<Semaphore>,
    requests: AtomicU64,
    /// Dernier contrôle de santé. Le verrou n'en laisse courir qu'un à la fois.
    health: Mutex<Option<(Instant, bool)>>,
}

type Reply = Response<Either<Full<Bytes>, FileBody>>;

/// Corps d'un objet, lu sur le disque par un fil à part. Une erreur coupe la connexion : le client ne
/// peut pas prendre un objet incomplet pour un objet entier.
pub struct FileBody {
    blocks: mpsc::Receiver<std::io::Result<Bytes>>,
    left: u64,
    /// La connexion travaille jusqu'au dernier octet envoyé.
    _work: Work,
}

impl Body for FileBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        if self.left == 0 {
            return Poll::Ready(None);
        }
        match self.blocks.poll_recv(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(block))) => {
                self.left -= block.len() as u64;
                Poll::Ready(Some(Ok(Frame::data(block))))
            }
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(e))),
            Poll::Ready(None) => Poll::Ready(Some(Err(std::io::Error::other("lecture interrompue")))),
        }
    }

    fn is_end_stream(&self) -> bool {
        self.left == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.left)
    }
}

/// Une connexion dont l'écriture n'avance plus est coupée. Sans cela, un client qui ne lit pas ses réponses
/// garderait sa place sans fin, même sans clé.
struct Timed {
    stream: TcpStream,
    seat: Arc<Seat>,
    stalled: Option<Pin<Box<Sleep>>>,
}

impl Timed {
    fn watch<T>(&mut self, cx: &mut Context<'_>, done: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        if done.is_ready() {
            if self.stalled.take().is_some() {
                self.seat.stalled(false);
            }
            return done;
        }
        let stalled = self.stalled.get_or_insert_with(|| {
            self.seat.stalled(true);
            Box::pin(sleep(IDLE))
        });
        stalled.as_mut().poll(cx).map(|()| Err(io::ErrorKind::TimedOut.into()))
    }
}

impl AsyncRead for Timed {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Timed {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let done = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.watch(cx, done)
    }

    fn poll_write_vectored(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[IoSlice<'_>]) -> Poll<io::Result<usize>> {
        let done = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.watch(cx, done)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Une erreur S3 : statut, code lu par les SDK, message.
struct Failure(StatusCode, &'static str, &'static str);

impl Failure {
    const NO_KEY: Self = Self(StatusCode::NOT_FOUND, "NoSuchKey", "Cet objet n'existe pas.");
    const BUSY: Self = Self(StatusCode::SERVICE_UNAVAILABLE, "SlowDown", "Trop de transferts en cours.");
    const INTERNAL: Self = Self(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", "Erreur interne : voir le journal.");
    const UNSUPPORTED: Self =
        Self(StatusCode::NOT_IMPLEMENTED, "NotImplemented", "Cette fonction de S3 n'est pas prise en charge.");
}

impl From<AuthError> for Failure {
    fn from(e: AuthError) -> Self {
        let (status, code, message) = match e {
            AuthError::Missing => (StatusCode::FORBIDDEN, "AccessDenied", "Requête non signée."),
            AuthError::Malformed => {
                (StatusCode::BAD_REQUEST, "AuthorizationHeaderMalformed", "Signature illisible, ou région erronée.")
            }
            AuthError::UnknownKey => (StatusCode::FORBIDDEN, "InvalidAccessKeyId", "Clé d'accès inconnue."),
            AuthError::Skewed => (
                StatusCode::FORBIDDEN,
                "RequestTimeTooSkewed",
                "L'heure du client et celle du serveur diffèrent de plus de 15 minutes.",
            ),
            AuthError::BodyHash => {
                (StatusCode::NOT_IMPLEMENTED, "NotImplemented", "Le corps doit être signé en entier (x-amz-content-sha256).")
            }
            AuthError::Mismatch => {
                (StatusCode::FORBIDDEN, "SignatureDoesNotMatch", "Signature incorrecte : vérifier la clé secrète.")
            }
        };
        Self(status, code, message)
    }
}

impl From<StoreError> for Failure {
    fn from(e: StoreError) -> Self {
        if matches!(e, StoreError::Digest) {
            return Self(
                StatusCode::BAD_REQUEST,
                "XAmzContentSHA256Mismatch",
                "Le contenu reçu diffère de l'empreinte annoncée.",
            );
        }
        journal::error(format!("{e}"));
        Self::INTERNAL
    }
}

impl App {
    pub fn new(config: Config, store: Store) -> Self {
        Self {
            config,
            store,
            transfers: Arc::new(Semaphore::new(MAX_TRANSFERS)),
            requests: AtomicU64::new(1),
            health: Mutex::new(None),
        }
    }

    async fn handle(self: Arc<Self>, req: Request<Incoming>, seat: Arc<Seat>) -> Result<Reply, Infallible> {
        let started = Instant::now();
        let id = format!("{:016X}", self.requests.fetch_add(1, Ordering::Relaxed));
        let (method, path) = (req.method().clone(), req.uri().path().to_owned());
        if path == "/health" && method == Method::GET {
            return Ok(self.health().await);
        }
        let mut reply = self.route(req, &seat).await.unwrap_or_else(|Failure(status, code, message)| {
            let xml = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error><Code>{code}</Code><Message>{message}</Message><RequestId>{id}</RequestId></Error>"
            );
            let mut r = Response::new(Either::Left(Full::from(xml)));
            *r.status_mut() = status;
            r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
            r
        });
        // Échappé : un chemin peut porter, même sans clé, des caractères qui commandent le terminal du lecteur.
        // Coupé : n'importe qui peut demander un chemin de 64 Ko, et remplir ainsi le journal.
        let shown = &path.as_bytes()[..path.len().min(MAX_LOGGED_PATH)];
        let cut = if shown.len() < path.len() { "…" } else { "" };
        let (status, ms) = (reply.status().as_u16(), started.elapsed().as_millis());
        journal::line(format!("{id} {method} {}{cut} {status} {ms} ms", shown.escape_ascii()));
        if let Ok(id) = HeaderValue::from_str(&id) {
            reply.headers_mut().insert("x-amz-request-id", id);
        }
        Ok(reply)
    }

    async fn health(self: Arc<Self>) -> Reply {
        let mut last = self.health.lock().await;
        let ok = match *last {
            Some((at, ok)) if at.elapsed() < HEALTH_TTL => ok,
            _ => {
                let app = self.clone();
                let ok = match tokio::task::spawn_blocking(move || app.store.writable()).await {
                    Ok(Ok(())) => true,
                    Ok(Err(e)) => {
                        journal::error(format!("dossier des objets non accessible en écriture : {e}"));
                        false
                    }
                    Err(_) => false,
                };
                *last = Some((Instant::now(), ok));
                ok
            }
        };
        drop(last);
        let (status, text) =
            if ok { (StatusCode::OK, "ok\n") } else { (StatusCode::SERVICE_UNAVAILABLE, "stockage indisponible\n") };
        let mut r = Response::new(Either::Left(Full::from(text)));
        *r.status_mut() = status;
        r
    }

    async fn route(self: &Arc<Self>, req: Request<Incoming>, seat: &Arc<Seat>) -> Result<Reply, Failure> {
        let (path, query) = (req.uri().path(), req.uri().query().unwrap_or(""));
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        let c = &self.config;
        let body_hash = Verifier { region: &c.region, access_key: &c.access_key, secret_key: &c.secret_key }.verify(
            req.method().as_str(),
            path,
            query,
            req.headers(),
            now,
        )?;
        let work = seat.work();

        // `x-id` ne fait que nommer l'opération ; tout autre paramètre en demanderait une que nous n'avons pas.
        if query.split('&').any(|p| !p.is_empty() && !p.starts_with("x-id=")) {
            return Err(Failure::UNSUPPORTED);
        }
        let decoded = percent_decode(path).and_then(|p| String::from_utf8(p).ok()).ok_or(Failure(
            StatusCode::BAD_REQUEST,
            "InvalidURI",
            "Chemin illisible.",
        ))?;
        let (bucket, key) = decoded.strip_prefix('/').and_then(|p| p.split_once('/').or(Some((p, "")))).unwrap_or_default();
        if bucket.is_empty() {
            return Err(Failure::UNSUPPORTED);
        }
        if bucket != self.config.bucket {
            return Err(Failure(StatusCode::NOT_FOUND, "NoSuchBucket", "Ce seau n'existe pas."));
        }
        if key.is_empty() {
            return if req.method() == Method::HEAD { Ok(empty(StatusCode::OK)) } else { Err(Failure::UNSUPPORTED) };
        }
        if key.len() > MAX_KEY {
            return Err(Failure(StatusCode::BAD_REQUEST, "KeyTooLongError", "Clé de plus de 1024 octets."));
        }
        if asks_unsupported(req.method(), req.headers()) {
            return Err(Failure::UNSUPPORTED);
        }
        let key = key.to_owned();
        match *req.method() {
            // Seul un dépôt a un corps : lui seul doit en annoncer l'empreinte. Le SDK Java ne la donne pas ailleurs.
            Method::PUT => self.put(key, body_hash.ok_or(AuthError::BodyHash)?, req).await,
            Method::GET => self.get(key, Some(work)).await,
            Method::HEAD => self.get(key, None).await,
            Method::DELETE => self.delete(key).await,
            _ => Err(Failure(StatusCode::METHOD_NOT_ALLOWED, "MethodNotAllowed", "Méthode non prise en charge.")),
        }
    }

    async fn permit(&self) -> Result<OwnedSemaphorePermit, Failure> {
        match timeout(IDLE, self.transfers.clone().acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err(Failure::BUSY),
        }
    }

    async fn put(self: &Arc<Self>, key: String, expected: [u8; 32], req: Request<Incoming>) -> Result<Reply, Failure> {
        let length = req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
            .ok_or(Failure(StatusCode::LENGTH_REQUIRED, "MissingContentLength", "Content-Length est obligatoire."))?;
        if length > self.config.max_object {
            return Err(Failure(StatusCode::BAD_REQUEST, "EntityTooLarge", "Objet plus grand que la taille permise."));
        }
        let content_type = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .filter(|v| v.len() <= 256)
            .unwrap_or("application/octet-stream")
            .to_owned();
        let permit = self.permit().await?;

        let (tx, mut rx) = mpsc::channel::<Bytes>(4);
        let app = self.clone();
        // Le fil d'écriture ne range l'objet que si le canal s'est fermé après le dernier octet.
        let (done, complete) = oneshot::channel::<()>();
        let writing = tokio::task::spawn_blocking(move || -> Result<Option<Card>, StoreError> {
            let _permit = permit;
            let mut writer = app.store.writer(&key, &content_type)?;
            while let Some(chunk) = rx.blocking_recv() {
                writer.write(&chunk)?;
            }
            if complete.blocking_recv().is_err() {
                return Ok(None);
            }
            writer.commit(&expected).map(Some)
        });

        let mut body = req.into_body();
        let received = loop {
            match timeout(IDLE, body.frame()).await {
                Err(_) | Ok(Some(Err(_))) => break false,
                Ok(None) => break true,
                Ok(Some(Ok(frame))) => {
                    // Un envoi refusé veut dire que le fil d'écriture a échoué : son erreur est lue plus bas.
                    if let Ok(data) = frame.into_data()
                        && tx.send(data).await.is_err()
                    {
                        break false;
                    }
                }
            }
        };
        if received {
            let _ = done.send(());
        } else {
            drop(done);
        }
        drop(tx);
        let card = match writing.await {
            Ok(result) => result?,
            Err(e) => {
                journal::error(format!("écriture interrompue : {e}"));
                return Err(Failure::INTERNAL);
            }
        };
        let card = card.ok_or(Failure(StatusCode::BAD_REQUEST, "IncompleteBody", "Le corps n'est pas arrivé en entier."))?;
        let mut reply = empty(StatusCode::OK);
        reply.headers_mut().insert(header::ETAG, etag(&card)?);
        Ok(reply)
    }

    async fn get(self: &Arc<Self>, key: String, body: Option<Work>) -> Result<Reply, Failure> {
        let with_body = body.is_some();
        let permit = self.permit().await?;
        let app = self.clone();
        let (found, card) = oneshot::channel::<Result<Option<(Card, Option<Vec<u8>>)>, StoreError>>();
        let (tx, blocks) = mpsc::channel(2);
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            // Le contenu est contrôlé avant le premier octet envoyé : un objet abîmé donne une erreur nette.
            let opened = app.store.read(&key).and_then(|r| match r {
                Some(mut r) if with_body => r.check().map(|()| Some(r)),
                other => Ok(other),
            });
            let mut reader = match opened {
                Ok(Some(r)) => r,
                Ok(None) => return drop(found.send(Ok(None))),
                Err(e) => return drop(found.send(Err(e))),
            };
            let small = if with_body { reader.take_small() } else { None };
            let whole = small.is_some();
            if found.send(Ok(Some((reader.card.clone(), small)))).is_err() || whole || !with_body {
                return;
            }
            loop {
                let block = reader.next_block();
                let last = !matches!(&block, Ok(b) if !b.is_empty());
                if matches!(&block, Ok(b) if b.is_empty())
                    || runtime.block_on(tx.send_timeout(block.map(Bytes::from), IDLE)).is_err()
                    || last
                {
                    return;
                }
            }
        });
        let (card, small) = card.await.map_err(|_| Failure::INTERNAL)??.ok_or(Failure::NO_KEY)?;
        let mut reply = Response::new(match (small, body) {
            (Some(content), _) => Either::Left(Full::from(content)),
            (None, Some(work)) => Either::Right(FileBody { blocks, left: card.size, _work: work }),
            (None, None) => Either::Left(Full::default()),
        });
        let h = reply.headers_mut();
        h.insert(header::ETAG, etag(&card)?);
        h.insert(header::CONTENT_LENGTH, card.size.into());
        let content_type = HeaderValue::from_str(&card.content_type);
        h.insert(header::CONTENT_TYPE, content_type.unwrap_or(HeaderValue::from_static("application/octet-stream")));
        let modified = httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(card.modified));
        h.insert(header::LAST_MODIFIED, HeaderValue::from_str(&modified).map_err(|_| Failure::INTERNAL)?);
        Ok(reply)
    }

    /// Supprimer un objet absent réussit, comme dans S3.
    async fn delete(self: &Arc<Self>, key: String) -> Result<Reply, Failure> {
        let app = self.clone();
        match tokio::task::spawn_blocking(move || app.store.delete(&key)).await {
            Ok(result) => result.map_err(StoreError::from)?,
            Err(_) => return Err(Failure::INTERNAL),
        };
        Ok(empty(StatusCode::NO_CONTENT))
    }
}

/// En-têtes dont l'effet serait perdu en silence : mieux vaut refuser que faire croire.
fn asks_unsupported(method: &Method, headers: &HeaderMap) -> bool {
    // Les seuls en-têtes propres à S3 qui ne demandent rien, ou rien que Sompitra ne fasse déjà.
    const HARMLESS: [&str; 7] = [
        "x-amz-date",
        "x-amz-content-sha256",
        "x-amz-checksum-",
        "x-amz-sdk-checksum-algorithm",
        "x-amz-user-agent",
        "x-amz-storage-class",
        "x-amz-expected-bucket-owner",
    ];
    // Un client qui lit par morceaux colle les réponses bout à bout : l'objet rendu en entier à chaque fois
    // donnerait un faux fichier. Une condition ignorée ferait écrire, effacer ou rendre un autre objet.
    const ALWAYS: [&str; 3] = ["range", "if-match", "if-unmodified-since"];
    // À la lecture, ces conditions n'évitent qu'un transfert : les ignorer est permis.
    const WRITING: [&str; 2] = ["if-none-match", "if-modified-since"];
    const DESCRIPTION: [&str; 5] = ["cache-control", "content-disposition", "content-encoding", "content-language", "expires"];
    let reading = matches!(*method, Method::GET | Method::HEAD);
    headers.keys().map(|k| k.as_str()).any(|k| {
        (k.starts_with("x-amz-") && !HARMLESS.iter().any(|p| k.starts_with(p)))
            || ALWAYS.contains(&k)
            || (!reading && WRITING.contains(&k))
            || (*method == Method::PUT && DESCRIPTION.contains(&k))
    })
}

fn empty(status: StatusCode) -> Reply {
    let mut r = Response::new(Either::Left(Full::default()));
    *r.status_mut() = status;
    r
}

fn etag(card: &Card) -> Result<HeaderValue, Failure> {
    HeaderValue::from_str(&format!("\"{}\"", card.md5)).map_err(|_| Failure::INTERNAL)
}

/// Sert jusqu'à ce que `stop` se termine, puis laisse finir les requêtes en cours.
pub async fn serve(listener: TcpListener, app: Arc<App>, stop: impl Future<Output = ()>) {
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let seats = Seats::default();
    let (closing, _) = watch::channel(false);
    let mut stop = std::pin::pin!(stop);
    'open: loop {
        let stream = tokio::select! {
            s = listener.accept() => match s {
                Ok((stream, _)) => stream,
                Err(e) => {
                    // Plus de descripteur libre, par exemple : attendre plutôt que tourner à vide.
                    journal::error(format!("connexion refusée : {e}"));
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            () = &mut stop => break,
        };
        let permit = loop {
            if let Ok(permit) = connections.clone().try_acquire_owned() {
                break permit;
            }
            seats.free_one();
            // Si toutes les places travaillent, l'une d'elles pourra partir un peu plus tard.
            tokio::select! {
                p = connections.clone().acquire_owned() => break p.expect("sémaphore jamais fermé"),
                () = sleep(Duration::from_millis(100)) => (),
                () = &mut stop => break 'open,
            }
        };
        let _ = stream.set_nodelay(true);
        let (app, seat, mut closed) = (app.clone(), seats.take(), closing.subscribe());
        tokio::spawn(async move {
            let _permit = permit;
            let timed = Timed { stream, seat: seat.clone(), stalled: None };
            let of_service = seat.clone();
            let service = service_fn(move |req| app.clone().handle(req, of_service.clone()));
            let connection = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(IDLE)
                .max_buf_size(64 * 1024)
                .serve_connection(TokioIo::new(timed), service);
            let mut connection = std::pin::pin!(connection);
            // Une connexion coupée par le client n'est pas une erreur du service.
            tokio::select! {
                _ = connection.as_mut() => return,
                () = seat.asked_to_leave() => return,
                _ = closed.wait_for(|c| *c) => connection.as_mut().graceful_shutdown(),
            }
            let _ = connection.await;
        });
    }
    drop(listener);
    closing.send_replace(true);
    let _ = timeout(DRAIN, connections.acquire_many(MAX_CONNECTIONS as u32)).await;
}
