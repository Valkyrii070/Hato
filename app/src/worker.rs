//! Runs work that talks to the network or the desktop's services on a
//! background thread, so the window never freezes, and hands the result back
//! to the window's thread.

use hato_engine::Store;
use std::path::PathBuf;

pub(crate) fn runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    static RT: std::sync::OnceLock<Result<tokio::runtime::Runtime, String>> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
    })
    .as_ref()
    .map_err(|e| e.clone())
}

/// Runs `work` on a background thread, then calls `done` with the result on
/// the window's thread.
pub fn run_plain<T, W, D>(work: W, done: D)
where
    T: Send + 'static,
    W: FnOnce(&tokio::runtime::Runtime) -> T + Send + 'static,
    D: FnOnce(Result<T, String>) + 'static,
{
    let (tx, rx) = futures_channel::oneshot::channel::<Result<T, String>>();
    std::thread::spawn(move || {
        let _ = tx.send(runtime().map(work));
    });
    gtk::glib::spawn_future_local(async move {
        match rx.await {
            Ok(result) => done(result),
            Err(_) => done(Err("the background task stopped unexpectedly".into())),
        }
    });
}

/// Like `run_plain`, with its own connection to the mail store.
pub fn run<T, W, D>(db: PathBuf, work: W, done: D)
where
    T: Send + 'static,
    W: FnOnce(&Store, &tokio::runtime::Runtime) -> T + Send + 'static,
    D: FnOnce(Result<T, String>) + 'static,
{
    run_plain(
        move |rt| Store::open(&db).map(|store| work(&store, rt)).map_err(|e| e.to_string()),
        move |r| done(r.and_then(|inner| inner)),
    );
}
