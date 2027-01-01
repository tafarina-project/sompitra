//! Le service HTTP : cinq opérations S3 (seau et objets, adressage par chemin) et le contrôle de santé.

use std::convert::Infallible;
use std::io::{self, IoSlice};
use std::net::SocketAddr;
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
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::time::{Sleep, sleep, timeout};

use crate::config::Config;
use crate::journal;
use crate::report::{Now, Report};
use crate::seats::{Seat, Seats, Work};
use crate::sigv4::{AuthError, Verifier, percent_decode};
use crate::store::{Card, MAX_KEY, Store, StoreError};

/// Connexions ouvertes. Au-delà, une connexion inutile cède sa place.
pub const MAX_CONNECTIONS: usize = 512;
/// Dépôts, et lectures d'objets trop grands pour partir d'un coup. Ils durent autant que le client est lent :
/// au-delà, le suivant attend. Un dépôt ouvre deux fichiers, l'objet puis son dossier : avec les connexions et les
/// travaux brefs, 512 + 2 × 192 + 64 = 960, sous les 1 024 fichiers ouverts permis d'habitude à un programme.
const MAX_TRANSFERS: usize = 192;
/// Parmi eux, contrôles de grands objets avant envoi, pour ne pas disperser le disque.
const MAX_CHECKS: usize = 64;
/// Travaux brefs : fiches, petits objets, suppressions. À part des transferts : des clients lents ne les retiennent pas.
const MAX_QUICK: usize = 64;
/// Tampon d'envoi du noyau, qui le double. Sans cette borne il atteint 4 Mo, et le noyau ne redemande des
/// données qu'une fois un bon tiers vidé : un client lent mais régulier passait pour muet au bout de `IDLE`.
const SEND_BUFFER: u32 = 256 * 1024;
/// Un client muet, à la lecture comme à l'écriture, est coupé.
const IDLE: Duration = Duration::from_secs(30);
/// Durée de validité d'un contrôle de santé : il écrit sur le disque, et n'importe qui peut le demander.
const HEALTH_TTL: Duration = Duration::from_secs(1);
/// Durée maximale d'une demande de rapport.
const REPORT_TIME: Duration = Duration::from_secs(5);
/// Longueur du chemin gardée au journal.
const MAX_LOGGED_PATH: usize = 512;
/// Délai laissé aux transferts en cours à l'arrêt du service.
const DRAIN: Duration = Duration::from_secs(8);

pub struct App {
    config: Config,
    store: Store,
    transfers: Arc<Semaphore>,
    checks: Arc<Semaphore>,
    quick: Arc<Semaphore>,
    connections: Arc<Semaphore>,
    report: Report,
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
    const BAD_DIGEST: Self = Self(StatusCode::BAD_REQUEST, "BadDigest", "Le contenu reçu diffère de l'empreinte annoncée.");
    const INTERNAL: Self = Self(StatusCode::INTERNAL_SERVER_ERROR, "InternalError", "Erreur interne : voir le journal.");
    const UNSUPPORTED: Self =
        Self(StatusCode::NOT_IMPLEMENTED, "NotImplemented", "Cette fonction de S3 n'est pas prise en charge.");
}

impl From<AuthError> for Failure {
    fn from(e: AuthError) -> Self {
        let (status, code, message) = match e {
            AuthError::Link => (StatusCode::NOT_IMPLEMENTED, "NotImplemented", "Les liens signés ne sont pas pris en charge."),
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
        if matches!(e, StoreError::Kept) {
            return Self(
                StatusCode::FORBIDDEN,
                "AccessDenied",
                "Objet gardé : ni suppression ni remplacement avant son échéance.",
            );
        }
        if matches!(e, StoreError::Digest) {
            return Self(
                StatusCode::BAD_REQUEST,
                "XAmzContentSHA256Mismatch",
                "Le contenu reçu diffère de l'empreinte annoncée.",
            );
        }
        if matches!(e, StoreError::Md5) {
            return Self::BAD_DIGEST;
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
            checks: Arc::new(Semaphore::new(MAX_CHECKS)),
            quick: Arc::new(Semaphore::new(MAX_QUICK)),
            connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            report: Report::default(),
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
        let (status, took) = (reply.status().as_u16(), started.elapsed());
        self.report.request(method.as_str(), status, took);
        let ms = took.as_millis();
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

    async fn report(self: &Arc<Self>) -> Reply {
        let app = self.clone();
        let disk = tokio::task::spawn_blocking(move || app.store.disk().ok()).await.ok().flatten();
        let text = self.report.text(&Now {
            connections: MAX_CONNECTIONS - self.connections.available_permits(),
            transfers: MAX_TRANSFERS - self.transfers.available_permits(),
            disk,
        });
        let mut r = Response::new(Either::Left(Full::from(text)));
        r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"));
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

    async fn put(self: &Arc<Self>, key: String, expected: [u8; 32], req: Request<Incoming>) -> Result<Reply, Failure> {
        // Aucun fichier ne peut porter ce nom : l'objet ne pourrait pas être exporté. Lire et supprimer restent permis.
        if key.contains('\0') {
            return Err(Failure(StatusCode::BAD_REQUEST, "InvalidURI", "Une clé ne peut pas contenir d'octet nul."));
        }
        if let Some(sum) = only(req.headers(), "x-amz-checksum-sha256")?
            && sum.as_bytes() != base64(&expected).as_bytes()
        {
            return Err(Failure::BAD_DIGEST);
        }
        let md5 = only(req.headers(), "content-md5")?.cloned();
        if md5.as_ref().is_some_and(|m| !looks_like_md5(m.as_bytes())) {
            return Err(Failure(StatusCode::BAD_REQUEST, "InvalidDigest", "Content-MD5 illisible."));
        }
        let length = req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
            .ok_or(Failure(StatusCode::LENGTH_REQUIRED, "MissingContentLength", "Content-Length est obligatoire."))?;
        if length > self.config.max_object {
            return Err(Failure(StatusCode::BAD_REQUEST, "EntityTooLarge", "Objet plus grand que la taille permise."));
        }
        let content_type = only(req.headers(), "content-type")?
            .map_or(Some("application/octet-stream"), |v| v.to_str().ok().filter(|v| v.len() <= 256))
            .ok_or(Failure(StatusCode::BAD_REQUEST, "InvalidArgument", "Content-Type : 256 caractères ASCII au plus."))?
            .to_owned();
        let permit = place(&self.transfers).await.ok_or(Failure::BUSY)?;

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
            if md5.is_some_and(|m| m.as_bytes() != base64(&writer.md5()).as_bytes()) {
                return Err(StoreError::Md5);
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
        // D'abord la fiche, avec le contenu s'il est petit : de quoi répondre sans jamais attendre un client lent.
        let (app, first_key) = (self.clone(), key.clone());
        let first = self.quick(move || {
            let Some(mut r) = app.store.read(&first_key)? else { return Ok(None) };
            // Un petit contenu est déjà lu : HEAD le contrôle aussi. D'un grand objet, HEAD ne contrôle que la fiche.
            if r.is_small() {
                r.check()?;
            }
            let small = if with_body { r.take_small() } else { None };
            Ok(Some((r.card, small)))
        });
        let (mut card, mut small) = first.await?.ok_or(Failure::NO_KEY)?;
        let (tx, blocks) = mpsc::channel(1);
        if with_body && small.is_none() {
            // Les deux attentes partagent un délai. Aucun fichier n'est ouvert pendant ce temps.
            let places = timeout(IDLE, async {
                let transfer = self.transfers.clone().acquire_owned().await;
                (transfer, self.checks.clone().acquire_owned().await)
            });
            let (Ok(transfer), Ok(check)) = places.await.map_err(|_| Failure::BUSY)? else { return Err(Failure::BUSY) };
            let app = self.clone();
            let (found, opened) = oneshot::channel();
            tokio::task::spawn_blocking(move || {
                let _transfer = transfer;
                // Le contenu est contrôlé avant le premier octet envoyé : un objet abîmé donne une erreur nette.
                let checked = app.store.read(&key).and_then(|r| r.map(|mut r| r.check().map(|()| r)).transpose());
                drop(check);
                let mut reader = match checked {
                    Ok(Some(r)) => r,
                    Ok(None) => return drop(found.send(Ok(None))),
                    Err(e) => return drop(found.send(Err(e))),
                };
                // Remplacé entre-temps, l'objet peut être devenu petit.
                let small = reader.take_small();
                let done = small.is_some();
                if found.send(Ok(Some((reader.card.clone(), small)))).is_err() || done {
                    return;
                }
                loop {
                    let block = reader.next_block();
                    if let Err(e) = &block {
                        journal::error(format!("lecture de « {} » interrompue : {e}", key.escape_debug()));
                    }
                    let last = !matches!(&block, Ok(b) if !b.is_empty());
                    // Pas de délai ici : la connexion coupe elle-même un client muet, et l'envoi échoue alors.
                    if matches!(&block, Ok(b) if b.is_empty()) || tx.blocking_send(block.map(Bytes::from)).is_err() || last {
                        return;
                    }
                }
            });
            (card, small) = opened.await.map_err(|_| Failure::INTERNAL)??.ok_or(Failure::NO_KEY)?;
        }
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
        self.quick(move || app.store.delete(&key)).await?;
        Ok(empty(StatusCode::NO_CONTENT))
    }

    /// Un travail bref sur le disque, qui n'attend jamais le client. Ses places bornent les fichiers ouverts.
    async fn quick<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, Failure> {
        let permit = place(&self.quick).await.ok_or(Failure::BUSY)?;
        let done = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        });
        Ok(done.await.map_err(|_| Failure::INTERNAL)??)
    }
}

/// Une place, ou rien si aucune ne se libère à temps.
async fn place(places: &Arc<Semaphore>) -> Option<OwnedSemaphorePermit> {
    timeout(IDLE, places.clone().acquire_owned()).await.ok()?.ok()
}

/// Un en-tête donné une seule fois, ou absent. Répété, il est ambigu : refusé.
fn only<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a HeaderValue>, Failure> {
    let mut all = headers.get_all(name).iter();
    match (all.next(), all.next()) {
        (one, None) => Ok(one),
        _ => Err(Failure(StatusCode::BAD_REQUEST, "InvalidArgument", "En-tête donné plusieurs fois.")),
    }
}

/// Seize octets en base64 : de quoi refuser un en-tête illisible avant de recevoir le corps.
fn looks_like_md5(text: &[u8]) -> bool {
    text.len() == 24 && text.ends_with(b"==") && text[..22].iter().all(|b| b.is_ascii_alphanumeric() || b"+/".contains(b))
}

/// La forme sous laquelle les clients annoncent une empreinte.
fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for part in bytes.chunks(3) {
        let n = part.iter().fold(0, |n, b| n << 8 | usize::from(*b)) << (8 * (3 - part.len()));
        for i in 0..4 {
            out.push(if i <= part.len() { DIGITS[n >> (18 - 6 * i) & 63] as char } else { '=' });
        }
    }
    out
}

/// Écoute à cette adresse, avec le tampon d'envoi dont héritent les connexions.
pub fn listen(address: SocketAddr) -> io::Result<TcpListener> {
    let socket = if address.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
    socket.set_reuseaddr(true)?;
    socket.set_send_buffer_size(SEND_BUFFER)?;
    socket.bind(address)?;
    socket.listen(1024)
}

/// En-têtes dont l'effet serait perdu en silence : mieux vaut refuser que faire croire.
fn asks_unsupported(method: &Method, headers: &HeaderMap) -> bool {
    // Les seuls en-têtes propres à S3 qui ne demandent rien, ou rien que Sompitra ne fasse déjà.
    const HARMLESS: [&str; 6] = [
        "x-amz-date",
        "x-amz-content-sha256",
        "x-amz-checksum-",
        "x-amz-sdk-checksum-algorithm",
        "x-amz-user-agent",
        "x-amz-storage-class",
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

/// Sert le rapport, sans signature, à qui atteint cette adresse. Peu de connexions, et brèves : personne ne
/// peut s'en servir pour gêner le service.
pub async fn serve_report(listener: TcpListener, app: Arc<App>) {
    let places = Arc::new(Semaphore::new(4));
    loop {
        let Ok(place) = places.clone().acquire_owned().await else { return };
        let Ok((stream, _)) = listener.accept().await else {
            sleep(Duration::from_millis(100)).await;
            continue;
        };
        let app = app.clone();
        tokio::spawn(async move {
            let _place = place;
            let service = service_fn(move |req: Request<Incoming>| {
                let app = app.clone();
                async move {
                    let known = req.uri().path() == "/metrics" && matches!(*req.method(), Method::GET | Method::HEAD);
                    let mut reply = if known { app.report().await } else { empty(StatusCode::NOT_FOUND) };
                    reply.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("close"));
                    Ok::<_, Infallible>(reply)
                }
            });
            let connection = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service);
            let _ = timeout(REPORT_TIME, connection).await;
        });
    }
}

/// Relit tous les objets à intervalle régulier, dans un fil à part.
pub fn check_regularly(app: Arc<App>) {
    let hours = app.config.check_hours;
    if hours > 0 {
        std::thread::spawn(move || {
            loop {
                app.report.check(&app.store);
                std::thread::sleep(Duration::from_secs(hours * 3600));
            }
        });
    }
}

/// Sert jusqu'à ce que `stop` se termine, puis laisse finir les requêtes en cours.
pub async fn serve(listener: TcpListener, app: Arc<App>, stop: impl Future<Output = ()>) {
    let connections = app.connections.clone();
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

#[cfg(test)]
mod tests {
    use super::base64;

    #[test]
    fn base64_de_la_norme() {
        // RFC 4648, § 10.
        for (raw, text) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE=")]
        {
            assert_eq!(base64(raw.as_bytes()), text);
        }
        assert_eq!(base64(&[0xfb, 0xff, 0xfe]), "+//+");
    }
}
