//! Les objets sur le disque : un fichier par objet, écrit à part, synchronisé puis renommé.
//!
//! Un fichier contient l'objet tel quel, suivi d'une fiche : la description en JSON, son empreinte
//! SHA-256, sa longueur (4 octets) et une marque de 8 octets. L'objet et sa description ne peuvent donc
//! pas être séparés, et un fichier tronqué se reconnaît. Le nom du fichier est l'empreinte de la clé :
//! aucune clé ne peut sortir du dossier.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use md5::Md5;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{hex, journal};

const MAGIC: &[u8; 8] = b"SOMPITR1";
/// Empreinte de la description, sa longueur, la marque.
const TAIL: u64 = 32 + 4 + 8;
const MAX_CARD: u64 = 16 * 1024;
const BLOCK: usize = 256 * 1024;
/// Un fichier jusqu'à cette taille est lu d'un coup.
const SMALL: u64 = 64 * 1024;
/// Fin de fichier lue d'abord : elle contient presque toujours toute la fiche.
const END: u64 = 4 * 1024;
/// Longueur maximale d'une clé, celle de S3.
pub const MAX_KEY: usize = 1024;

/// Description d'un objet, écrite avec lui.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    pub key: String,
    pub size: u64,
    pub sha256: String,
    pub md5: String,
    pub content_type: String,
    /// Secondes depuis 1970.
    pub modified: u64,
    /// Échéance, en secondes depuis 1970, avant laquelle l'objet ne peut être ni supprimé ni remplacé. Écrite
    /// avec l'objet : changer ou perdre le réglage ne libère pas ce qui est déjà gardé.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_until: Option<u64>,
}

#[derive(Debug)]
pub enum StoreError {
    /// Le corps reçu n'a pas l'empreinte annoncée.
    Digest,
    /// Le corps reçu n'a pas l'empreinte de `Content-MD5`.
    Md5,
    /// Le fichier de l'objet est abîmé.
    Damaged(String),
    /// L'objet est gardé jusqu'à son échéance.
    Kept,
    Io(io::Error),
}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Digest | Self::Md5 => write!(f, "contenu différent de l'empreinte annoncée"),
            Self::Damaged(why) => write!(f, "objet abîmé : {why}"),
            Self::Kept => write!(f, "objet gardé jusqu'à son échéance"),
            Self::Io(e) => write!(f, "disque : {e}"),
        }
    }
}

/// Un verrou par dossier d'objets : entre le contrôle de l'échéance et le renommage ou la suppression, personne
/// d'autre ne change un objet de ce dossier.
type Locks = Arc<[Mutex<()>; 256]>;

pub struct Store {
    objects: PathBuf,
    tmp: PathBuf,
    next: AtomicU64,
    locks: Locks,
    /// Secondes de garde des nouveaux objets.
    keep: u64,
    /// Garde le verrou du dossier tant que le service tourne.
    _lock: Option<File>,
}

/// Crée un dossier que seul le compte du service peut ouvrir, quel que soit l'umask.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// Crée un fichier que seul le compte du service peut lire. Échoue s'il existe déjà.
pub fn private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
}

/// Referme aux autres comptes un dossier créé par une ancienne version. Fermé, il protège tout ce qu'il
/// contient. Certains disques partagés refusent ce changement : le service démarre, et le dit.
fn close_to_others(dir: &Path) -> io::Result<()> {
    let mode = fs::metadata(dir)?.permissions().mode() & 0o7777;
    if mode & 0o077 != 0
        && let Err(e) = fs::set_permissions(dir, fs::Permissions::from_mode(mode & 0o700))
    {
        journal::error(format!("{} reste lisible par d'autres comptes : {e}", dir.display()));
    }
    Ok(())
}

fn new_locks() -> Locks {
    Arc::new(std::array::from_fn(|_| Mutex::new(())))
}

fn lock_of<'a>(locks: &'a Locks, path: &Path) -> MutexGuard<'a, ()> {
    let shard = path.parent().and_then(Path::file_name).and_then(|n| u8::from_str_radix(n.to_str()?, 16).ok());
    locks[usize::from(shard.expect("dossier d'objets"))].lock().unwrap_or_else(PoisonError::into_inner)
}

fn epoch() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// La fiche de l'objet rangé là, s'il est encore gardé. Un objet illisible n'empêche pas de le remplacer ni de le
/// supprimer, sauf si la garde est en service : dans le doute, il reste alors en place.
fn kept(path: &Path, keeping: bool) -> Result<Option<Card>, StoreError> {
    match File::open(path).map_err(StoreError::from).and_then(Reader::new) {
        Ok(r) => Ok(Some(r.card).filter(|c| c.keep_until.is_some_and(|end| end > epoch()))),
        Err(StoreError::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) if !keeping && unreadable(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Le défaut vient de l'objet lui-même. Une erreur passagère, comme trop de fichiers ouverts, n'en est pas un : la
/// prendre pour tel ferait effacer un objet gardé.
fn unreadable(e: &StoreError) -> bool {
    const EIO: i32 = 5;
    const EACCES: i32 = 13;
    const EBADMSG: i32 = 74;
    const EUCLEAN: i32 = 117;
    match e {
        StoreError::Damaged(_) => true,
        StoreError::Io(e) => matches!(e.raw_os_error(), Some(EIO | EACCES | EBADMSG | EUCLEAN)),
        _ => false,
    }
}

/// La même erreur, qui dit où.
fn at(path: &Path, e: &io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{} : {e}", path.display()))
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

impl Store {
    /// Ouvre le dossier pour y écrire : un seul service à la fois. Efface les dépôts interrompus.
    pub fn open(root: &Path) -> io::Result<Self> {
        let store = Self {
            objects: root.join("objects"),
            tmp: root.join("tmp"),
            next: AtomicU64::new(0),
            locks: new_locks(),
            keep: 0,
            _lock: None,
        };
        private_dir(&store.tmp)?;
        private_dir(&store.objects)?;
        let lock = OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(root.join("lock"))?;
        lock.try_lock().map_err(|e| match e {
            fs::TryLockError::WouldBlock => io::Error::other("un autre Sompitra se sert déjà de ce dossier"),
            fs::TryLockError::Error(e) => e,
        })?;
        // Après le verrou : ce dossier est bien le nôtre.
        close_to_others(&store.tmp)?;
        close_to_others(&store.objects)?;
        for i in 0..=255u8 {
            let shard = store.objects.join(hex(&[i]));
            private_dir(&shard).map_err(|e| at(&shard, &e))?;
        }
        sync_dir(&store.objects)?;
        sync_dir(root)?;
        for entry in fs::read_dir(&store.tmp)? {
            let entry = entry?;
            let path = entry.path();
            // Sompitra n'y crée que des fichiers : un dossier est à quelqu'un d'autre. Il ne gêne pas, il reste.
            if entry.file_type()?.is_dir() {
                journal::error(format!("{} : dossier étranger à Sompitra, laissé en place", path.display()));
                continue;
            }
            fs::remove_file(&path).map_err(|e| at(&path, &e))?;
        }
        Ok(Self { _lock: Some(lock), ..store })
    }

    /// Ouvre le dossier en lecture, sans verrou : pour contrôler ou exporter pendant que le service tourne.
    pub fn open_read_only(root: &Path) -> io::Result<Self> {
        let objects = root.join("objects");
        fs::read_dir(&objects)?;
        Ok(Self { objects, tmp: root.join("tmp"), next: AtomicU64::new(0), locks: new_locks(), keep: 0, _lock: None })
    }

    /// Garde les nouveaux objets ce nombre de jours.
    pub fn keep_days(mut self, days: u64) -> Self {
        self.keep = days * 86_400;
        self
    }

    fn path(&self, key: &str) -> PathBuf {
        let name = hex(&Sha256::digest(key.as_bytes()));
        self.objects.join(&name[..2]).join(&name[2..])
    }

    /// Octets libres pour ce compte, et taille du disque.
    pub fn disk(&self) -> io::Result<(u64, u64)> {
        let s = rustix::fs::statvfs(&self.objects)?;
        Ok((s.f_bavail * s.f_frsize, s.f_blocks * s.f_frsize))
    }

    /// Le dossier accepte-t-il une écriture ? Pour le contrôle de santé.
    pub fn writable(&self) -> io::Result<()> {
        let (probe, mut file) = self.tmp_file()?;
        let written = file.write_all(b"ok");
        // Disque plein : le fichier est créé mais ne s'écrit pas. Il s'efface dans tous les cas.
        written.and(fs::remove_file(probe))
    }

    /// Un fichier neuf dans `tmp`. Un nom déjà pris, par un dossier étranger par exemple, est sauté.
    fn tmp_file(&self) -> io::Result<(PathBuf, File)> {
        loop {
            let path = self.tmp.join(self.next.fetch_add(1, Ordering::Relaxed).to_string());
            match private_file(&path) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                made => return made.map(|file| (path, file)),
            }
        }
    }

    pub fn writer(&self, key: &str, content_type: &str) -> io::Result<Writer> {
        let (tmp, file) = self.tmp_file()?;
        Ok(Writer {
            file,
            tmp: Some(tmp),
            locks: self.locks.clone(),
            keep: self.keep,
            target: self.path(key),
            key: key.to_owned(),
            content_type: content_type.to_owned(),
            size: 0,
            sha: Sha256::new(),
            md5: Md5::new(),
        })
    }

    pub fn read(&self, key: &str) -> Result<Option<Reader>, StoreError> {
        let file = match File::open(self.path(key)) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let reader = Reader::new(file)?;
        if reader.card.key != key {
            return Err(StoreError::Damaged("la description est celle d'un autre objet".into()));
        }
        Ok(Some(reader))
    }

    /// Supprime l'objet. Faux s'il n'existait pas.
    pub fn delete(&self, key: &str) -> Result<bool, StoreError> {
        let path = self.path(key);
        let alone = lock_of(&self.locks, &path);
        if kept(&path, self.keep > 0)?.is_some() {
            return Err(StoreError::Kept);
        }
        let existed = match fs::remove_file(&path) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        drop(alone);
        // Même absent : une demande précédente a pu l'effacer sans que le disque l'ait encore retenu.
        sync_dir(path.parent().expect("chemin d'objet"))?;
        Ok(existed)
    }

    /// Passe sur chaque objet, contenu contrôlé. Un objet supprimé entre-temps est ignoré. Un dossier illisible ou un
    /// fichier étranger compte pour un défaut, et n'empêche pas de contrôler les autres objets.
    pub fn each(&self, mut f: impl FnMut(&Path, Result<Reader, StoreError>)) -> io::Result<()> {
        let unread = |e: &io::Error| StoreError::Io(io::Error::new(e.kind(), format!("dossier entier non contrôlé : {e}")));
        for shard in fs::read_dir(&self.objects)? {
            let shard = shard?.path();
            let entries = match fs::read_dir(&shard) {
                Ok(entries) => entries,
                Err(e) => {
                    f(&shard, Err(unread(&e)));
                    continue;
                }
            };
            for entry in entries {
                let (path, kind) = match entry {
                    Ok(entry) => (entry.path(), entry.file_type()),
                    Err(e) => {
                        f(&shard, Err(unread(&e)));
                        break;
                    }
                };
                // Ouvrir un tube sans écrivain attendrait sans fin.
                if kind.is_ok_and(|k| !k.is_file() && !k.is_symlink()) {
                    f(&path, Err(StoreError::Damaged("ce n'est pas un fichier".into())));
                    continue;
                }
                let file = match File::open(&path) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    other => other,
                };
                let checked = file.map_err(StoreError::from).and_then(Reader::new).and_then(|mut r| {
                    r.check()?;
                    if self.path(&r.card.key) != path {
                        return Err(StoreError::Damaged("le fichier n'est pas à la place de sa clé".into()));
                    }
                    Ok(r)
                });
                f(&path, checked);
            }
        }
        Ok(())
    }
}

impl Store {
    /// Range chaque fichier d'un dossier sous la clé de son chemin. S'arrête à la première erreur ; relancé,
    /// il reprend tout. Un lien ou un fichier spécial est refusé : il pourrait mener hors du dossier.
    pub fn import(&self, root: &Path, mut done: impl FnMut(Card)) -> Result<(), StoreError> {
        let mut dirs = vec![root.to_owned()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let (path, kind) = (entry.path(), entry.file_type()?);
                if kind.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let refused = |why: &str| StoreError::Io(io::Error::other(format!("{} : {why}", path.display())));
                if !kind.is_file() {
                    return Err(refused("ni fichier, ni dossier"));
                }
                let key = path.strip_prefix(root).ok().and_then(Path::to_str).ok_or_else(|| refused("nom illisible"))?;
                if key.len() > MAX_KEY {
                    return Err(refused("chemin de plus de 1024 octets"));
                }
                let mut source = File::open(&path)?;
                let mut writer = self.writer(key, "application/octet-stream")?;
                let mut block = vec![0u8; BLOCK];
                loop {
                    let n = source.read(&mut block)?;
                    if n == 0 {
                        break;
                    }
                    writer.write(&block[..n])?;
                }
                let sha = writer.sha.clone().finalize().into();
                done(writer.commit(&sha)?);
            }
        }
        Ok(())
    }
}

/// Un dépôt en cours. Abandonné sans `commit`, il ne laisse rien.
pub struct Writer {
    file: File,
    tmp: Option<PathBuf>,
    locks: Locks,
    keep: u64,
    target: PathBuf,
    key: String,
    content_type: String,
    size: u64,
    sha: Sha256,
    md5: Md5,
}

impl Writer {
    pub fn write(&mut self, chunk: &[u8]) -> io::Result<()> {
        self.file.write_all(chunk)?;
        self.sha.update(chunk);
        self.md5.update(chunk);
        self.size += chunk.len() as u64;
        Ok(())
    }

    /// Empreinte MD5 de ce qui est écrit.
    pub fn md5(&self) -> [u8; 16] {
        self.md5.clone().finalize().into()
    }

    /// Écrit la fiche après le contenu, à la place de la précédente s'il y en a une, et attend le disque.
    fn describe(&mut self, card: &Card) -> io::Result<()> {
        let json = serde_json::to_vec(card)?;
        let mut tail = Sha256::digest(&json).to_vec();
        tail.extend((json.len() as u32).to_be_bytes());
        tail.extend(MAGIC);
        self.file.set_len(self.size)?;
        self.file.seek(SeekFrom::Start(self.size))?;
        self.file.write_all(&json)?;
        self.file.write_all(&tail)?;
        self.file.sync_all()
    }

    /// Range l'objet si son contenu a l'empreinte attendue. Au retour, il est sur le disque : une coupure
    /// de courant ne le perd pas, et l'ancien objet de même clé reste entier jusqu'au renommage.
    pub fn commit(mut self, expected: &[u8; 32]) -> Result<Card, StoreError> {
        let sha = std::mem::take(&mut self.sha).finalize();
        if sha.as_slice() != expected {
            return Err(StoreError::Digest);
        }
        let locks = self.locks.clone();
        let new = Card {
            key: std::mem::take(&mut self.key),
            size: self.size,
            sha256: hex(&sha),
            md5: hex(&std::mem::take(&mut self.md5).finalize()),
            content_type: std::mem::take(&mut self.content_type),
            modified: 0,
            keep_until: None,
        };
        // La fiche dépend de l'objet en place, et l'écrire peut être long : le verrou n'est pris qu'ensuite. Si l'objet
        // gardé a changé entre-temps, on recommence ; au second tour, il ne peut plus que rester ou échoir.
        let card = loop {
            let old = kept(&self.target, self.keep > 0)?;
            let now = epoch();
            let card = match &old {
                // Le même dépôt, renvoyé par un client qui n'a pas reçu la réponse : il réussit et garde l'échéance.
                Some(old) => Card { modified: old.modified, keep_until: old.keep_until, ..new.clone() },
                None => Card { modified: now, keep_until: (self.keep > 0).then(|| now + self.keep), ..new.clone() },
            };
            if old.as_ref().is_some_and(|old| *old != card) {
                return Err(StoreError::Kept);
            }
            self.describe(&card)?;
            let _alone = lock_of(&locks, &self.target);
            if kept(&self.target, self.keep > 0)? != old {
                continue;
            }
            let tmp = self.tmp.take().expect("dépôt rangé une seule fois");
            if let Err(e) = fs::rename(&tmp, &self.target) {
                self.tmp = Some(tmp);
                return Err(e.into());
            }
            break card;
        };
        sync_dir(self.target.parent().expect("chemin d'objet"))?;
        Ok(card)
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if let Some(tmp) = self.tmp.take() {
            let _ = fs::remove_file(tmp);
        }
    }
}

/// Un objet ouvert. Il reste lisible même si sa clé est supprimée ou remplacée pendant la lecture.
#[derive(Debug)]
pub struct Reader {
    file: File,
    pub card: Card,
    left: u64,
    /// Contenu d'un petit objet, déjà en mémoire : ce qui est contrôlé est ce qui est rendu.
    small: Option<Vec<u8>>,
}

impl Reader {
    fn new(file: File) -> Result<Self, StoreError> {
        let damaged = |why: &str| StoreError::Damaged(why.to_owned());
        let total = file.metadata()?.len();
        if total < TAIL {
            return Err(damaged("fichier trop court"));
        }
        let last = |size: u64| -> io::Result<Vec<u8>> {
            let mut bytes = vec![0u8; size as usize];
            file.read_exact_at(&mut bytes, total - size)?;
            Ok(bytes)
        };
        let mut end = last(if total <= SMALL { total } else { END })?;
        let tail: [u8; TAIL as usize] = end[end.len() - TAIL as usize..].try_into().expect("longueur de la fin");
        if &tail[36..] != MAGIC {
            return Err(damaged("fin de fichier absente"));
        }
        let len = u64::from(u32::from_be_bytes(tail[32..36].try_into().expect("quatre octets")));
        if len > MAX_CARD || len + TAIL > total {
            return Err(damaged("description illisible"));
        }
        if len + TAIL > end.len() as u64 {
            end = last(len + TAIL)?;
        }
        let json = &end[end.len() - (TAIL + len) as usize..end.len() - TAIL as usize];
        if Sha256::digest(json).as_slice() != &tail[..32] {
            return Err(damaged("description altérée"));
        }
        let card: Card = serde_json::from_slice(json).map_err(|_| damaged("description illisible"))?;
        if card.size != total - TAIL - len {
            return Err(damaged("taille différente de la description"));
        }
        let small = (total <= SMALL).then(|| {
            end.truncate(card.size as usize);
            end
        });
        Ok(Self { file, left: card.size, card, small })
    }

    /// Le contenu est-il déjà en mémoire ?
    pub fn is_small(&self) -> bool {
        self.small.is_some()
    }

    /// Tout le contenu, s'il est déjà en mémoire.
    pub fn take_small(&mut self) -> Option<Vec<u8>> {
        self.left = if self.small.is_some() { 0 } else { self.left };
        self.small.take()
    }

    /// Le bloc suivant, vide à la fin.
    pub fn next_block(&mut self) -> io::Result<Vec<u8>> {
        if let Some(content) = self.take_small() {
            return Ok(content);
        }
        let size = self.left.min(BLOCK as u64);
        let mut block = Vec::with_capacity(size as usize);
        if (&self.file).take(size).read_to_end(&mut block)? as u64 != size {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= size;
        Ok(block)
    }

    /// Relit tout le contenu, compare son empreinte, puis revient au début.
    pub fn check(&mut self) -> Result<(), StoreError> {
        let intact = |sha: Sha256| match hex(&sha.finalize()) == self.card.sha256 {
            true => Ok(()),
            false => Err(StoreError::Damaged("contenu altéré".into())),
        };
        let mut sha = Sha256::new();
        if let Some(content) = &self.small {
            sha.update(content);
            return intact(sha);
        }
        let mut block = vec![0u8; self.left.min(BLOCK as u64) as usize];
        while self.left > 0 {
            let size = self.left.min(BLOCK as u64) as usize;
            self.file.read_exact(&mut block[..size])?;
            sha.update(&block[..size]);
            self.left -= size as u64;
        }
        intact(sha)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.left = self.card.size;
        Ok(())
    }
}

/// Chemin d'export d'une clé, sous le dossier donné. Un segment vide, `.` ou `..` est neutralisé.
pub fn export_path(root: &Path, key: &str) -> PathBuf {
    key.split('/').fold(root.to_owned(), |path, part| {
        path.join(match part {
            "" => "%",
            "." => "%2E",
            ".." => "%2E%2E",
            _ => part,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(store: &Store, key: &str, body: &[u8]) -> Card {
        let mut w = store.writer(key, "text/plain").unwrap();
        w.write(body).unwrap();
        w.commit(&Sha256::digest(body).into()).unwrap()
    }

    fn get(store: &Store, key: &str) -> Vec<u8> {
        let mut r = store.read(key).unwrap().unwrap();
        r.check().unwrap();
        let mut out = Vec::new();
        loop {
            let block = r.next_block().unwrap();
            if block.is_empty() {
                return out;
            }
            out.extend(block);
        }
    }

    fn tmp_files(dir: &Path) -> usize {
        fs::read_dir(dir.join("tmp")).unwrap().count()
    }

    #[test]
    fn rend_ce_qui_est_depose() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for size in [0, 1, SMALL as usize - 300, SMALL as usize, BLOCK - 1, BLOCK, BLOCK + 1, 3 * BLOCK + 7] {
            let body: Vec<u8> = (0..size).map(|i| (i * 7 % 251) as u8).collect();
            let card = put(&store, "a/b", &body);
            assert_eq!(card.size, size as u64);
            assert_eq!(get(&store, "a/b"), body);
        }
        assert_eq!(tmp_files(dir.path()), 0);
        assert!(store.delete("a/b").unwrap());
        assert!(!store.delete("a/b").unwrap());
        assert!(store.read("a/b").unwrap().is_none());
    }

    #[test]
    fn objets_reserves_au_compte_du_service() {
        let dir = tempfile::tempdir().unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let (objects, tmp) = (dir.path().join("objects"), dir.path().join("tmp"));
        // Dossiers d'une ancienne version, ouverts à tous.
        for d in [&objects, &tmp] {
            fs::create_dir(d).unwrap();
            fs::set_permissions(d, fs::Permissions::from_mode(0o775)).unwrap();
        }
        let store = Store::open(dir.path()).unwrap();
        put(&store, "k", b"x");
        let path = store.path("k");
        assert_eq!([mode(&objects), mode(&tmp), mode(path.parent().unwrap()), mode(&path)], [0o700, 0o700, 0o700, 0o600]);
        assert_eq!(mode(&dir.path().join("lock")), 0o600);
    }

    #[test]
    fn une_longue_fiche_se_relit() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        // Chaque octet de la clé prend six octets dans la fiche, qui dépasse alors la première lecture.
        let key = "\u{1}".repeat(MAX_KEY);
        for size in [10, 2 * BLOCK] {
            let body = vec![7u8; size];
            put(&store, &key, &body);
            assert_eq!(get(&store, &key), body);
        }
    }

    #[test]
    fn une_cle_ne_sort_pas_du_dossier() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        // Une clé peut aussi être le préfixe d'une autre, ce qu'un dossier par segment ne permettrait pas.
        for key in ["../../etc/passwd", "/absolue", "a", "a/b", "a//b", "é\u{202e}/x"] {
            put(&store, key, key.as_bytes());
        }
        for key in ["../../etc/passwd", "/absolue", "a", "a/b", "a//b", "é\u{202e}/x"] {
            assert_eq!(get(&store, key), key.as_bytes());
        }
        assert_eq!(export_path(Path::new("/x"), "../..//b"), Path::new("/x/%2E%2E/%2E%2E/%/b"));
    }

    #[test]
    fn depot_abandonne_ou_faux_ne_laisse_rien() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        put(&store, "k", b"ancien");
        let mut w = store.writer("k", "").unwrap();
        w.write(b"nouv").unwrap();
        assert_eq!(get(&store, "k"), b"ancien");
        assert!(matches!(w.commit(&[0; 32]), Err(StoreError::Digest)));
        let mut w = store.writer("k", "").unwrap();
        w.write(b"nouv").unwrap();
        drop(w);
        assert_eq!(get(&store, "k"), b"ancien");
        assert_eq!(tmp_files(dir.path()), 0);
    }

    #[test]
    fn dossier_ouvert_une_seule_fois_et_restes_effaces() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert!(Store::open(dir.path()).is_err());
        drop(store);
        fs::write(dir.path().join("tmp/7"), "dépôt coupé").unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(tmp_files(dir.path()), 0);
        store.writable().unwrap();
        assert_eq!(tmp_files(dir.path()), 0);
    }

    #[test]
    fn toute_alteration_est_vue() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        put(&store, "k", b"une preuve");
        let path = store.path("k");
        let good = fs::read(&path).unwrap();
        let sound = || store.read("k").and_then(|r| r.unwrap().check()).is_ok();
        assert!(sound());
        for i in 0..good.len() {
            let mut bad = good.clone();
            bad[i] ^= 1;
            fs::write(&path, &bad).unwrap();
            assert!(!sound(), "octet {i} changé sans être vu");
            fs::write(&path, &good[..i]).unwrap();
            assert!(!sound(), "fichier coupé à {i} sans être vu");
        }
        fs::write(&path, &good).unwrap();
        assert!(sound());
        fs::copy(&path, store.path("autre")).unwrap();
        assert!(store.read("autre").is_err());
        let mut results = Vec::new();
        store.each(|_, r| results.push(r.is_ok())).unwrap();
        results.sort();
        assert_eq!(results, [false, true]);
    }

    #[test]
    fn une_entree_etrangere_n_arrete_ni_le_controle_ni_le_demarrage() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for i in 0..20 {
            put(&store, &i.to_string(), b"x");
        }
        drop(store);
        fs::write(dir.path().join("objects/.DS_Store"), b"x").unwrap();
        for name in ["tmp/autre", "tmp/0", "tmp/1", "objects/00/dossier"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        let socket = dir.path().join("objects/00/prise");
        let _socket = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        fs::write(dir.path().join("tmp/7"), b"reste").unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(tmp_files(dir.path()), 3);
        // Les noms « 0 » et « 1 » sont pris par des dossiers : ni la santé ni un dépôt n'en souffrent.
        store.writable().unwrap();
        put(&store, "0", b"x");
        let (mut good, mut bad) = (0, Vec::new());
        store.each(|path, r| if r.is_ok() { good += 1 } else { bad.push(path.to_owned()) }).unwrap();
        bad.sort();
        let strangers = ["objects/.DS_Store", "objects/00/dossier", "objects/00/prise"].map(|n| dir.path().join(n));
        assert_eq!((good, bad), (20, strangers.to_vec()));
    }

    #[test]
    fn un_fichier_a_la_place_d_un_dossier_est_nomme() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("objects")).unwrap();
        fs::write(dir.path().join("objects/ab"), b"x").unwrap();
        let e = Store::open(dir.path()).err().unwrap().to_string();
        assert!(e.contains("objects/ab"), "{e}");
    }

    #[test]
    fn importe_un_dossier_sous_les_cles_de_ses_chemins() {
        let (dir, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::open(dir.path()).unwrap();
        put(&store, "pieces/1/a", b"ancien");
        fs::create_dir_all(files.path().join("pieces/1")).unwrap();
        fs::write(files.path().join("pieces/1/a"), b"nouveau").unwrap();
        fs::write(files.path().join("vide"), b"").unwrap();
        let mut keys = Vec::new();
        store.import(files.path(), |card| keys.push(card.key)).unwrap();
        keys.sort();
        assert_eq!(keys, ["pieces/1/a", "vide"]);
        assert_eq!(get(&store, "pieces/1/a"), b"nouveau");
        std::os::unix::fs::symlink("/etc/passwd", files.path().join("lien")).unwrap();
        assert!(store.import(files.path(), |_| ()).is_err());
        assert!(store.read("lien").unwrap().is_none());
        assert_eq!(tmp_files(dir.path()), 0);
    }

    fn try_put(store: &Store, key: &str, body: &[u8]) -> Result<Card, StoreError> {
        let mut w = store.writer(key, "text/plain").unwrap();
        w.write(body).unwrap();
        w.commit(&Sha256::digest(body).into())
    }

    #[test]
    fn un_objet_garde_reste_meme_sans_le_reglage() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        put(&store, "avant", b"libre");
        let store = store.keep_days(1);
        let first = put(&store, "k", b"preuve");
        for store in [store, Store::open(dir.path()).unwrap_or_else(|_| Store::open_read_only(dir.path()).unwrap())] {
            assert!(matches!(store.delete("k"), Err(StoreError::Kept)));
            assert!(matches!(try_put(&store, "k", b"autre"), Err(StoreError::Kept)));
            // Renvoyer le même contenu réussit, sans repousser l'échéance.
            assert_eq!(try_put(&store, "k", b"preuve").unwrap(), first);
            assert_eq!(get(&store, "k"), b"preuve");
        }
        assert_eq!(tmp_files(dir.path()), 0);
        // Un objet déposé avant n'est pas gardé.
        assert!(Store::open(dir.path()).unwrap().keep_days(1).delete("avant").unwrap());
    }

    #[test]
    fn un_objet_se_libere_a_son_echeance() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.keep = 2;
        put(&store, "a", b"1");
        put(&store, "b", b"1");
        assert!(store.delete("a").is_err());
        std::thread::sleep(std::time::Duration::from_millis(2100));
        assert!(store.delete("a").unwrap());
        assert_eq!(get(&store, "b"), b"1");
        put(&store, "b", b"2");
        assert_eq!(get(&store, "b"), b"2");
    }

    #[test]
    fn dans_le_doute_un_objet_abime_reste() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap().keep_days(1);
        put(&store, "k", b"x");
        fs::write(store.path("k"), b"illisible, et assez long pour porter une fin de fichier").unwrap();
        assert!(matches!(store.delete("k"), Err(StoreError::Damaged(_))));
        assert!(matches!(try_put(&store, "k", b"y"), Err(StoreError::Damaged(_))));
        // Sans la garde, il se supprime comme avant.
        assert!(store.keep_days(0).delete("k").unwrap());
    }

    #[test]
    fn un_objet_illisible_se_remplace_et_se_supprime() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for body in [b"court".to_vec(), vec![7; 2 * SMALL as usize]] {
            put(&store, "k", &body);
            fs::write(store.path("k"), b"x").unwrap();
            assert!(store.delete("k").unwrap());
            put(&store, "k", &body);
            fs::write(store.path("k"), b"x").unwrap();
            put(&store, "k", &body);
            assert_eq!(get(&store, "k"), body);
        }
        for (code, own) in [(5, true), (13, true), (24, false), (23, false), (12, false)] {
            assert_eq!(unreadable(&io::Error::from_raw_os_error(code).into()), own, "{code}");
        }
    }

    #[test]
    fn un_depot_abime_mais_garde_se_repare_sans_changer_d_echeance() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap().keep_days(1);
        let first = put(&store, "k", b"preuve");
        let file = OpenOptions::new().write(true).open(store.path("k")).unwrap();
        file.write_all_at(b"X", 0).unwrap();
        assert!(store.read("k").unwrap().unwrap().check().is_err());
        assert_eq!(try_put(&store, "k", b"preuve").unwrap(), first);
        assert_eq!(get(&store, "k"), b"preuve");
    }

    #[test]
    fn un_seul_de_plusieurs_depots_simultanes_est_garde() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap().keep_days(1);
        for round in 0..20 {
            let key = format!("k{round}");
            let won: Vec<u8> = std::thread::scope(|s| {
                let all: Vec<_> = (0..8u8)
                    .map(|i| {
                        (
                            i,
                            s.spawn({
                                let (store, key) = (&store, &key);
                                move || try_put(store, key, &[i]).is_ok()
                            }),
                        )
                    })
                    .collect();
                all.into_iter().filter_map(|(i, t)| t.join().unwrap().then_some(i)).collect()
            });
            assert_eq!(won.len(), 1);
            assert_eq!(get(&store, &key), won);
        }
    }

    #[test]
    fn lecture_en_cours_pendant_un_remplacement() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        put(&store, "k", b"un");
        let mut r = store.read("k").unwrap().unwrap();
        put(&store, "k", b"deux");
        assert_eq!(r.next_block().unwrap(), b"un");
    }
}
