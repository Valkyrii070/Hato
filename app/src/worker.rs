//! Runs engine work that talks to the network on a background thread, so the
//! window never freezes, and hands the result back to the window's thread.

use hato_engine::Store;
use std::path::PathBuf;

/// Runs `work` on a background thread with its own connection to the mail
/// store, then calls `done` with the result on the window's thread.
pub fn run<T, W, D>(db: PathBuf, work: W, done: D)
where
    T: Send + 'static,
    W: FnOnce(&Store, &tokio::runtime::Runtime) -> T + Send + 'static,
    D: FnOnce(Result<T, String>) + 'static,
{
    let (tx, rx) = futures_channel::oneshot::channel::<Result<T, String>>();
    std::thread::spawn(move || {
        let result = (|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            let store = Store::open(&db).map_err(|e| e.to_string())?;
            Ok(work(&store, &rt))
        })();
        let _ = tx.send(result);
    });
    gtk::glib::spawn_future_local(async move {
        match rx.await {
            Ok(result) => done(result),
            Err(_) => done(Err("the background task stopped unexpectedly".into())),
        }
    });
}
