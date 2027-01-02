//! The service process itself.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use time::OffsetDateTime;
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    time::sleep,
};
use tt_cache_model::Secret;
use tt_cache_run::exists;
use tt_cache_service::{Event, Patience, Settings, Shared};
use tt_cache_storage::{Limits, Storage};

use super::{READY, SAY, process::Service};
use crate::{
    access::{Access, decide},
    env::Env,
    job::{Job, now},
};

/// Turborepo stores its artifacts under this team, which is the folder in the storage.
const TEAM: &str = "turbo";
/// The storage can take this long to confirm an upload.
const UPLOAD_ANSWER: Duration = Duration::from_secs(12);

pub async fn serve() {
    let mut settings = String::new();
    let Some(env) = std::io::stdin().read_to_string(&mut settings).ok().and_then(|_| Env::from_json(&settings)) else { return };
    match prepare(&env).await {
        Ok(ready) => ready.run(&env).await,
        Err(why) => println!("{SAY}{why}; remote cache disabled"),
    }
}

struct Ready {
    listener: TcpListener,
    shared: Arc<Shared>,
    _spool: tempfile::TempDir,
}

async fn prepare(env: &Env) -> Result<Ready, String> {
    let Access { target, credential, writer, note } = decide(env, OffsetDateTime::now_utc())?;
    if let Some(note) = note {
        println!("{SAY}{note}");
    }
    let job = Arc::new(Job::open(env).ok_or("no private job folder")?);
    if job.storage_is_down() {
        return Err("the storage failed earlier in this job".to_owned());
    }
    // `tt-cache run` gives all caches together this long to start
    let left = env.get("TT_CACHE_DEADLINE").and_then(|end| end.parse::<u64>().ok()).map_or(10, |end| end.saturating_sub(now()));
    if left == 0 {
        return Err("no time left to start".to_owned());
    }
    let probe = Duration::from_secs(env.number("TT_CACHE_PROBE_TIME", 5).clamp(1, left));
    let storage = Storage::remote(target, credential, Limits { probe, ..Limits::default() }).map_err(|e| e.to_string())?;
    if let Err(error) = storage.probe().await {
        if error.is_outage() {
            job.mark_storage_down();
        }
        return Err(error.to_string());
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| format!("no port: {}", e.kind()))?;
    let port = listener.local_addr().map_err(|e| format!("no port: {}", e.kind()))?.port();
    let private = fs::Permissions::from_mode(0o700);
    let spool = tempfile::Builder::new().prefix("service-").permissions(private).tempdir_in(&job.dir);
    let spool = spool.map_err(|e| format!("no private folder: {}", e.kind()))?;
    let token = || random_token().map_err(|e| format!("no random token: {}", e.kind()));
    let (turbo_token, dotnet_token, sccache_token) = (token()?, token()?, token()?);
    // a build process gets it as a file: its environment is shown in build logs
    let dotnet_token_file = spool.path().join("dotnet-token");
    fs::write(&dotnet_token_file, &dotnet_token).map_err(|e| format!("no token file: {}", e.kind()))?;
    // what a writer uploads was compiled in this run, never in an earlier and perhaps dirty build on this computer
    let entries = spool.path().join("dotnet");
    fs::create_dir(&entries).map_err(|e| format!("no folder for .NET entries: {}", e.kind()))?;
    let (patience, max_upload) = (patience(env), env.number("TT_CACHE_REMOTE_BODY_LIMIT", 2 << 30));
    let settings = Settings {
        turbo_token: Secret::new(turbo_token.clone()),
        dotnet_token: Secret::new(dotnet_token),
        sccache_token: Secret::new(sccache_token.clone()),
        writer,
        spool_dir: spool.path().to_owned(),
        max_upload,
        patience,
    };
    let log = Log::create(&Service::of(std::process::id()).log(&job)).map_err(|e| format!("no log: {}", e.kind()))?;
    let shared = Arc::new(Shared::new(settings, storage, move |event| {
        if event == Event::StorageDown {
            job.mark_storage_down();
        }
        log.write(&event);
    }));

    let (cache, may) = if writer.is_some() { ("remote:rw,local:rw", "read-write") } else { ("remote:r,local:rw", "read-only") };
    // Turborepo has one time limit for all downloads of a run and one for all uploads, so they fit the largest. This service gives up earlier
    let download = env.number("TT_CACHE_REMOTE_CACHE_TIMEOUT", patience.most.as_secs() + 5);
    let upload = env.number("TT_CACHE_REMOTE_CACHE_UPLOAD_TIMEOUT", (UPLOAD_ANSWER + patience.for_bytes(max_upload)).as_secs());
    println!("{SAY}up on 127.0.0.1:{port} ({may})");
    let ready = |name: &str, value: &dyn std::fmt::Display| println!("{READY}{name}={value}");
    ready("TURBO_API", &format_args!("http://127.0.0.1:{port}"));
    ready("TURBO_TOKEN", &turbo_token);
    ready("TURBO_TEAM", &TEAM);
    ready("TURBO_CACHE", &cache);
    ready("TURBO_REMOTE_CACHE_TIMEOUT", &download);
    ready("TURBO_REMOTE_CACHE_UPLOAD_TIMEOUT", &upload);
    ready("TT_CACHE_DNCACHE_REMOTE", &format_args!("http://127.0.0.1:{port}/dotnet"));
    ready("TT_CACHE_DNCACHE_TOKEN_FILE", &dotnet_token_file.display());
    ready("TT_CACHE_SCCACHE_REMOTE", &format_args!("http://127.0.0.1:{port}/sccache"));
    ready("TT_CACHE_SCCACHE_TOKEN", &sccache_token);
    if writer.is_some() {
        ready("TT_CACHE_SCCACHE_WRITER", &1);
        ready("TT_CACHE_DNCACHE_DIR", &entries.display());
        ready("TT_CACHE_DNCACHE_WRITER", &1);
    }
    Ok(Ready { listener, shared, _spool: spool })
}

fn patience(env: &Env) -> Patience {
    let most = Duration::from_secs(env.number("TT_CACHE_REMOTE_MAX_TIMEOUT", 600));
    Patience { bytes_per_second: env.number("TT_CACHE_REMOTE_MIN_BPS", 4 << 20), most, ..Patience::default() }
}

impl Ready {
    async fn run(self, env: &Env) {
        let pid = std::process::id();
        // the checkout lock does not wait for processes that are listed here: this one writes nothing in the checkout
        let idle = env.path("TT_CACHE_IDLE_DIR").map(|dir| dir.join(pid.to_string()));
        if let Some(file) = &idle {
            let _ = file.parent().map(fs::create_dir_all);
            let _ = fs::write(file, format!("{pid}\n"));
        }
        hang_up();

        let interval = Duration::from_secs(env.number("TT_CACHE_WATCHDOG_INTERVAL", 3).max(1));
        if env.get("TT_CACHE_TURBO_WATCHDOG") != Some("0") {
            let shared = self.shared.clone();
            tokio::spawn(async move { shared.watch(interval).await });
        }
        let owner = env.number("TT_CACHE_OWNER_PID", 0);
        let (stop, stopped) = tokio::sync::watch::channel(());
        let mut serving = tokio::spawn(tt_cache_service::serve(self.listener, self.shared, async move {
            let mut stopped = stopped;
            let _ = stopped.changed().await;
        }));
        tokio::select! {
            _ = &mut serving => {}
            () = told_to_stop() => {}
            () = left_alone(owner) => {}
        }
        drop(stop);
        // an upload that is under way may finish, a tool that keeps its connection open may not hold us
        tokio::select! {
            _ = &mut serving => {}
            () = sleep(Duration::from_secs(2)) => {}
        }
    }
}

/// The starting process reads until every writer has closed the pipe.
fn hang_up() {
    let _ = std::io::stdout().flush();
    if let Ok(null) = OpenOptions::new().write(true).open("/dev/null") {
        let _ = rustix::stdio::dup2_stdout(null);
    }
}

async fn told_to_stop() {
    match signal(SignalKind::terminate()) {
        Ok(mut terminate) => {
            terminate.recv().await;
        }
        Err(_) => std::future::pending().await,
    }
}

/// Completes when the run that started the service is gone. Without an owner it never does.
async fn left_alone(owner: u32) {
    if owner <= 1 {
        std::future::pending::<()>().await;
    }
    while exists(owner) {
        sleep(Duration::from_secs(1)).await;
    }
}

fn random_token() -> std::io::Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Problems only, and never a URL or a credential: see [`Event`].
struct Log(Mutex<File>);

impl Log {
    fn create(path: &Path) -> std::io::Result<Self> {
        Ok(Self(Mutex::new(OpenOptions::new().create_new(true).append(true).mode(0o600).open(path)?)))
    }

    fn write(&self, event: &Event) {
        let line = match event {
            Event::Failed { name, error } => format!("{name}: {error}"),
            Event::TooSlow { name } => format!("{name}: too slow; the task runs instead"),
            Event::Corrupt { name } => format!("{name}: damaged in the storage or cut on the way; the task runs instead"),
            Event::StorageDown => "the storage is down: this run goes on with the local cache only".to_owned(),
        };
        if let Ok(mut file) = self.0.lock() {
            let _ = writeln!(file, "tt-cache service: {line}");
        }
    }
}
