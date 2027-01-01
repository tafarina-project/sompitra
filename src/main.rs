use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use sompitra::config::{self, Config};
use sompitra::journal;
use sompitra::server::{App, MAX_CONNECTIONS, check_regularly, listen, serve, serve_report};
use sompitra::store::{Reader, Store, export_path, private_dir, private_file};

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
    journal::flush();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let config = Config::read(&config::env)?;
    let store = Store::open(&config.data).map_err(|e| format!("dossier {} : {e}", config.data.display()))?;
    let store = store.keep_days(config.keep_days);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        // Un fil par connexion au plus, et de quoi répondre au contrôle de santé.
        .max_blocking_threads(MAX_CONNECTIONS + 16)
        .enable_all()
        .build()
        .map_err(|e| format!("démarrage : {e}"))?;
    runtime.block_on(async {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
        let mut int = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
        let listener = listen(config.listen).map_err(|e| format!("écoute sur {} : {e}", config.listen))?;
        // Par le journal : une sortie qui ne s'écrit pas n'empêche pas de démarrer.
        journal::line(format!(
            "Sompitra {} : seau « {} », région « {} », sur {}",
            env!("CARGO_PKG_VERSION"),
            config.bucket,
            config.region,
            config.listen
        ));
        let report = config.report;
        let app = Arc::new(App::new(config, store));
        if let Some(address) = report {
            let listener = listen(address).map_err(|e| format!("rapport sur {address} : {e}"))?;
            journal::line(format!("rapport sur http://{address}/metrics"));
            tokio::spawn(serve_report(listener, app.clone()));
        }
        check_regularly(app.clone());
        serve(listener, app, async move {
            tokio::select! { _ = term.recv() => (), _ = int.recv() => () }
        })
        .await;
        journal::line("Sompitra arrêté".into());
        Ok(())
    })
}

fn walk(mut each: impl FnMut(Reader) -> Result<(), String>) -> Result<(), String> {
    let dir = config::data(&config::env);
    let store = Store::open_read_only(&dir).map_err(|e| format!("dossier {} : {e}", dir.display()))?;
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
        .map_err(|e| format!("dossier {} : {e}", dir.display()))?;
    println!("{good} objets intacts ({bytes} octets), {bad} en défaut");
    if bad == 0 { Ok(()) } else { Err("des objets sont en défaut".into()) }
}

fn verify() -> Result<(), String> {
    walk(|_| Ok(()))
}

/// Les copies sont, comme les objets, réservées au compte qui exporte.
fn export(root: &Path) -> Result<(), String> {
    walk(|mut reader| {
        let path = export_path(root, &reader.card.key);
        let mut copy = |file: &mut std::fs::File| -> std::io::Result<()> {
            loop {
                let block = reader.next_block()?;
                if block.is_empty() {
                    return file.sync_all();
                }
                file.write_all(&block)?;
            }
        };
        let made = private_dir(path.parent().unwrap_or(root)).and_then(|()| private_file(&path));
        // Interrompue, une copie porterait le nom d'un objet entier. Un fichier qui était déjà là n'est pas touché.
        made.and_then(|mut file| copy(&mut file).inspect_err(|_| drop(std::fs::remove_file(&path))))
            .map_err(|e| format!("export vers {} : {e}", path.display()))
    })
}

/// Pour reprendre les fichiers d'un autre stockage. Un objet de même clé est remplacé.
fn import(root: &Path) -> Result<(), String> {
    let dir = config::data(&config::env);
    let days = config::keep_days(&config::env)?;
    let store = Store::open(&dir).map_err(|e| format!("dossier {} : {e}", dir.display()))?.keep_days(days);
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
    let address = config::listen(&config::env)?;
    let connect = |address: SocketAddr| TcpStream::connect_timeout(&address, Duration::from_secs(2));
    let local = |ip: std::net::IpAddr| SocketAddr::new(ip, address.port());
    let ask = || -> std::io::Result<String> {
        let mut s = match address {
            a if !a.ip().is_unspecified() => connect(a)?,
            SocketAddr::V4(_) => connect(local(Ipv4Addr::LOCALHOST.into()))?,
            // Selon la machine, `[::]` ne reçoit pas l'IPv4, ou l'adresse locale n'existe qu'en IPv4.
            SocketAddr::V6(_) => {
                connect(local(Ipv6Addr::LOCALHOST.into())).or_else(|_| connect(local(Ipv4Addr::LOCALHOST.into())))?
            }
        };
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        s.set_write_timeout(Some(Duration::from_secs(5)))?;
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
