use std::io::{Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use sompitra::config::{Config, DEFAULT_LISTEN};
use sompitra::journal;
use sompitra::server::{App, serve};
use sompitra::store::{Reader, Store, export_path};

const USAGE: &str = "sompitra                    démarre le service
sompitra verify             relit chaque objet et contrôle son empreinte
sompitra export <dossier>   recopie chaque objet dans un fichier au nom de sa clé
sompitra import <dossier>   range chaque fichier sous la clé de son chemin, service arrêté
sompitra health             0 si le service répond et peut écrire
sompitra version            version du programme";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        [] | ["serve"] => run(),
        ["verify"] => verify(),
        ["export", dir] => export(Path::new(dir)),
        ["import", dir] => import(Path::new(dir)),
        ["health"] => health(),
        ["version"] => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => Err(USAGE.to_owned()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let config = Config::from_env()?;
    let store = Store::open(&config.data).map_err(|e| format!("dossier {} : {e}", config.data.display()))?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("démarrage : {e}"))?;
    runtime.block_on(async {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
        let mut int = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
        let listener =
            tokio::net::TcpListener::bind(config.listen).await.map_err(|e| format!("écoute sur {} : {e}", config.listen))?;
        println!(
            "Sompitra {} : seau « {} », région « {} », sur {}",
            env!("CARGO_PKG_VERSION"),
            config.bucket,
            config.region,
            config.listen
        );
        serve(listener, Arc::new(App::new(config, store)), async move {
            tokio::select! { _ = term.recv() => (), _ = int.recv() => () }
        })
        .await;
        journal::line("Sompitra arrêté".into());
        journal::flush();
        Ok(())
    })
}

fn data() -> String {
    std::env::var("SOMPITRA_DATA").unwrap_or_else(|_| "/data".into())
}

fn walk(mut each: impl FnMut(Reader) -> Result<(), String>) -> Result<(), String> {
    let dir = data();
    let store = Store::open_read_only(Path::new(&dir)).map_err(|e| format!("dossier {dir} : {e}"))?;
    let (mut good, mut bad, mut bytes) = (0u64, 0u64, 0u64);
    store
        .each(|path, reader| {
            let size = reader.as_ref().map_or(0, |r| r.card.size);
            match reader.map_err(|e| e.to_string()).and_then(&mut each) {
                Ok(()) => (good, bytes) = (good + 1, bytes + size),
                Err(e) => {
                    bad += 1;
                    eprintln!("{} : {e}", path.display());
                }
            }
        })
        .map_err(|e| format!("dossier {dir} : {e}"))?;
    println!("{good} objets intacts ({bytes} octets), {bad} en défaut");
    if bad == 0 { Ok(()) } else { Err("des objets sont en défaut".into()) }
}

fn verify() -> Result<(), String> {
    walk(|_| Ok(()))
}

fn export(root: &Path) -> Result<(), String> {
    walk(|mut reader| {
        let path = export_path(root, &reader.card.key);
        let copy = |reader: &mut Reader| -> std::io::Result<()> {
            std::fs::create_dir_all(path.parent().unwrap_or(root))?;
            let mut file = std::fs::File::create_new(&path)?;
            loop {
                let block = reader.next_block()?;
                if block.is_empty() {
                    return file.sync_all();
                }
                file.write_all(&block)?;
            }
        };
        copy(&mut reader).map_err(|e| format!("export vers {} : {e}", path.display()))
    })
}

/// L'inverse de l'export : pour reprendre les fichiers d'un autre stockage. Un objet de même clé est remplacé.
fn import(root: &Path) -> Result<(), String> {
    let dir = data();
    let store = Store::open(Path::new(&dir)).map_err(|e| format!("dossier {dir} : {e}"))?;
    let (mut count, mut bytes) = (0u64, 0u64);
    store
        .import(root, |card| {
            count += 1;
            bytes += card.size;
        })
        .map_err(|e| format!("import de {} interrompu après {count} objets : {e}", root.display()))?;
    println!("{count} objets rangés ({bytes} octets)");
    Ok(())
}

/// L'image n'a ni shell ni curl : le programme se contrôle lui-même.
fn health() -> Result<(), String> {
    let listen = std::env::var("SOMPITRA_LISTEN").unwrap_or_else(|_| DEFAULT_LISTEN.into());
    let mut address: std::net::SocketAddr = listen.parse().map_err(|_| format!("SOMPITRA_LISTEN « {listen} » illisible"))?;
    if address.ip().is_unspecified() {
        address.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
    }
    let ask = || -> std::io::Result<String> {
        let mut s = std::net::TcpStream::connect(address)?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        s.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut answer = String::new();
        s.read_to_string(&mut answer)?;
        Ok(answer)
    };
    match ask() {
        Ok(a) if a.starts_with("HTTP/1.1 200 ") => Ok(()),
        Ok(a) => Err(a.lines().next().unwrap_or("réponse vide").to_owned()),
        Err(e) => Err(format!("service injoignable : {e}")),
    }
}
