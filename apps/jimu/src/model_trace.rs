//! Local, metadata-only model diagnostics; never write to a protocol stream.
use std::{fs::OpenOptions, io, path::Path};
use tracing_subscriber::{Layer, Registry, filter::filter_fn, layer::SubscriberExt};

pub fn install(home: &Path) -> io::Result<()> {
    if std::env::var_os("JIMU_MODEL_TRACE").as_deref() == Some("0".as_ref()) {
        return Ok(());
    }
    std::fs::create_dir_all(home)?;
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(home.join("model-network.log"))?;
    let layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_target(false)
        .with_level(false)
        .with_writer(file)
        .with_filter(filter_fn(|meta| meta.target() == "jimu::model_network"));
    tracing::subscriber::set_global_default(Registry::default().with(layer))
        .map_err(io::Error::other)
}
