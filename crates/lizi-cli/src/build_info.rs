//! Packaging-only probe shared by the CLI and the native launcher. No user state is opened.
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Write},
    path::PathBuf,
};

pub fn requested() -> Option<io::Result<()>> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new("--build-info")) {
        return None;
    }
    Some((|| {
        let path = PathBuf::from(args.next().unwrap_or_default());
        if !path.is_absolute() || args.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--build-info requires one absolute path",
            ));
        }
        let payload = serde_json::json!({"version":env!("CARGO_PKG_VERSION"),"source_sha256":option_env!("LIZI_BUILD_SOURCE_SHA256").unwrap_or("")});
        File::create_new(path)?.write_all(payload.to_string().as_bytes())
    })())
}
