pub struct Dir(pub std::path::PathBuf);

impl Dir {
    pub fn new(label: &str) -> Self {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!(".test-{label}-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn available<T>(result: archive_primitives::Result<T>) -> Option<T> {
    match result {
        Err(archive_primitives::Error::Io {
            errno: 1 | 38,
            context: "io_uring_setup",
        }) => {
            eprintln!("io_uring_setup disabled by kernel or sandbox");
            None
        }
        other => Some(other.unwrap()),
    }
}
