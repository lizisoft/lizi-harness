use super::EventStore;
use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine as _;
use lizi_protocol::{new_id, AttachmentRef, EventKind, ImageAttachment, TraceEvent};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

const ATTACHMENT_DIR: &str = "attachments";

impl EventStore {
    /// Save decoded image bytes. Trace events retain only references relative to the session.
    pub fn save_attachments(
        &self,
        session_id: &str,
        images: &[ImageAttachment],
    ) -> Result<Vec<AttachmentRef>> {
        if images.is_empty() {
            return Ok(Vec::new());
        }

        let decoded = images
            .iter()
            .map(|image| -> Result<_> {
                let ext = image_extension(&image.mime_type)
                    .ok_or_else(|| anyhow!("unsupported image MIME type: {}", image.mime_type))?;
                let bytes = STANDARD
                    .decode(&image.data_base64)
                    .or_else(|_| STANDARD_NO_PAD.decode(&image.data_base64))
                    .with_context(|| format!("invalid image attachment base64: {}", image.name))?;
                if bytes.is_empty() {
                    return Err(anyhow!("empty image attachment: {}", image.name));
                }
                let filename = format!("{}.{ext}", new_id("img"));
                let reference = AttachmentRef {
                    path: format!("{ATTACHMENT_DIR}/{filename}"),
                    mime_type: image.mime_type.clone(),
                    name: image.name.clone(),
                };
                Ok((reference, filename, bytes))
            })
            .collect::<Result<Vec<_>>>()?;

        let dir = self.attachment_directory(session_id, true)?;
        let mut written = Vec::with_capacity(decoded.len());
        let mut references = Vec::with_capacity(decoded.len());
        for (reference, filename, bytes) in decoded {
            let path = dir.join(filename);
            if let Err(error) = write_new_file(&path, &bytes) {
                for pending in written {
                    let _ = fs::remove_file(pending);
                }
                return Err(error);
            }
            written.push(path);
            references.push(reference);
        }
        Ok(references)
    }

    /// Return the available images and count references that cannot safely be restored.
    pub fn load_attachments(
        &self,
        session_id: &str,
        references: &[AttachmentRef],
    ) -> (Vec<ImageAttachment>, usize) {
        if references.is_empty() {
            return (Vec::new(), 0);
        }
        let Ok(dir) = self.attachment_directory(session_id, false) else {
            return (Vec::new(), references.len());
        };
        let images = references
            .iter()
            .filter_map(|reference| {
                let bytes = read_attachment(&dir, attachment_filename(reference)?)?;
                Some(ImageAttachment {
                    name: reference.name.clone(),
                    mime_type: reference.mime_type.clone(),
                    data_base64: STANDARD.encode(bytes),
                })
            })
            .collect::<Vec<_>>();
        let missing = references.len() - images.len();
        (images, missing)
    }

    /// Copy the visible lineage's images into an independent session directory.
    pub(super) fn copy_session_attachments(
        &self,
        from_session_id: &str,
        new_session_id: &str,
        lineage: &[TraceEvent],
    ) -> Result<()> {
        let Ok(source) = self.attachment_directory(from_session_id, false) else {
            return Ok(());
        };
        let mut copied = HashSet::new();
        let mut destination = None;
        for event in lineage {
            let EventKind::UserMessage { attachments, .. } = &event.kind else {
                continue;
            };
            for reference in attachments {
                let Some(filename) = attachment_filename(reference) else {
                    continue;
                };
                if !copied.insert(filename) {
                    continue;
                }
                let Some(bytes) = read_attachment(&source, filename) else {
                    // Keep the same reference so resume reports the missing image in the fork.
                    continue;
                };
                let dir = match destination {
                    Some(ref dir) => dir,
                    None => destination.insert(self.attachment_directory(new_session_id, true)?),
                };
                write_new_file(&dir.join(filename), &bytes)?;
            }
        }
        Ok(())
    }

    fn attachment_directory(&self, session_id: &str, create: bool) -> Result<PathBuf> {
        Self::validate_session_id(session_id)?;
        let root = self.root_dir.canonicalize()?;
        let sessions = regular_child_directory(&root, "sessions", false)?;
        let session = regular_child_directory(&sessions, session_id, create)?;
        regular_child_directory(&session, ATTACHMENT_DIR, create)
    }
}

fn image_extension(mime_type: &str) -> Option<&'static str> {
    match mime_type.to_ascii_lowercase().as_str() {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

fn attachment_filename(reference: &AttachmentRef) -> Option<&str> {
    let (directory, filename) = reference.path.split_once('/')?;
    if directory != ATTACHMENT_DIR {
        return None;
    }
    let (stem, ext) = filename.split_once('.')?;
    let id = stem.strip_prefix("img_")?;
    if id.len() == 12
        && id.bytes().all(|byte| byte.is_ascii_hexdigit())
        && image_extension(&reference.mime_type) == Some(ext)
    {
        Some(filename)
    } else {
        None
    }
}

fn regular_child_directory(parent: &Path, name: &str, create: bool) -> Result<PathBuf> {
    let path = parent.join(name);
    if create {
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).with_context(|| format!("create {:?}", path)),
        }
    }
    if !fs::symlink_metadata(&path)?.file_type().is_dir() || path.canonicalize()? != path {
        return Err(anyhow!(
            "attachment store directory is not a regular session path: {:?}",
            path
        ));
    }
    Ok(path)
}

fn read_attachment(dir: &Path, filename: &str) -> Option<Vec<u8>> {
    let path = dir.join(filename);
    if !fs::symlink_metadata(&path).ok()?.file_type().is_file() || path.canonicalize().ok()? != path {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    (!bytes.is_empty()).then_some(bytes)
}

fn write_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("create image attachment {:?}", path))?;
    let result = file.write_all(bytes);
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result.with_context(|| format!("write image attachment {:?}", path))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_IMAGE: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+j2pQAAAAASUVORK5CYII=";

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            Self(std::env::temp_dir().join(new_id("lizi_store_attachments")))
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture_image(name: &str) -> ImageAttachment {
        ImageAttachment {
            name: name.to_string(),
            mime_type: "image/png".into(),
            data_base64: SAMPLE_IMAGE.into(),
        }
    }

    #[test]
    fn writes_binary_data_and_keeps_only_metadata_in_the_trace() {
        let temp = TestDirectory::new();
        let store = EventStore::new(&temp.0).unwrap();
        let reference = store
            .save_attachments("session", &[fixture_image("报告截图.png")])
            .unwrap();

        let file = store.session_dir("session").join(&reference[0].path);
        assert_eq!(fs::read(file).unwrap(), STANDARD.decode(SAMPLE_IMAGE).unwrap());
        store
            .append(&TraceEvent::new(
                "session",
                None,
                EventKind::UserMessage {
                    content: "查看截图".into(),
                    attachments: reference,
                },
            ))
            .unwrap();
        let history = fs::read_to_string(store.trace_path("session")).unwrap();
        assert!(history.contains("报告截图.png"));
        assert!(!history.contains(SAMPLE_IMAGE));
        assert!(!history.contains("data_base64"));

        let events = store.load_events("session").unwrap();
        let EventKind::UserMessage { attachments, .. } = &events[0].kind else {
            panic!("expected message metadata");
        };
        let (images, missing) = store.load_attachments("session", attachments);
        assert_eq!(missing, 0);
        assert_eq!(images[0].name, "报告截图.png");
        assert_eq!(images[0].mime_type, "image/png");
        assert_eq!(images[0].data_base64, SAMPLE_IMAGE);
    }

    #[test]
    fn fork_copies_only_reachable_images_and_retains_missing_references() {
        let temp = TestDirectory::new();
        let store = EventStore::new(&temp.0).unwrap();
        let source = "source";
        let attachments = store
            .save_attachments(source, &[fixture_image("kept.png"), fixture_image("missing.png")])
            .unwrap();
        fs::remove_file(store.session_dir(source).join(&attachments[1].path)).unwrap();
        let anchor = TraceEvent::new(
            source,
            None,
            EventKind::UserMessage {
                content: "the branch point".into(),
                attachments,
            },
        );
        store.append(&anchor).unwrap();

        let later = store
            .save_attachments(source, &[fixture_image("later.png")])
            .unwrap();
        let later_path = later[0].path.clone();
        store
            .append(&TraceEvent::new(
                source,
                Some(anchor.event_id.clone()),
                EventKind::UserMessage {
                    content: "after the branch point".into(),
                    attachments: later,
                },
            ))
            .unwrap();

        let (fork, _) = store.fork_session(source, Some(&anchor.event_id)).unwrap();
        store.delete_session(source).unwrap();
        let events = store.load_events(&fork).unwrap();
        assert_eq!(events.len(), 1);
        let EventKind::UserMessage { attachments, .. } = &events[0].kind else {
            panic!("expected forked message metadata");
        };
        assert_eq!(attachments.len(), 2);
        assert!(!store.session_dir(&fork).join(later_path).exists());
        let (images, missing) = store.load_attachments(&fork, attachments);
        assert_eq!(missing, 1);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].name, "kept.png");
        assert_eq!(images[0].data_base64, SAMPLE_IMAGE);
    }

    #[test]
    fn invalid_batch_is_rejected_before_writing_an_image() {
        let temp = TestDirectory::new();
        let store = EventStore::new(&temp.0).unwrap();
        let mut invalid = fixture_image("invalid.png");
        invalid.data_base64 = "not valid base64".into();
        assert!(store
            .save_attachments("session", &[fixture_image("valid.png"), invalid])
            .is_err());
        assert!(!store.session_dir("session").exists());
    }

    #[test]
    fn attachment_references_cannot_escape_to_other_sessions_or_alternate_paths() {
        let temp = TestDirectory::new();
        let store = EventStore::new(&temp.0).unwrap();
        let own = store
            .save_attachments("own", &[fixture_image("own.png")])
            .unwrap();
        let foreign = store
            .save_attachments("foreign", &[fixture_image("foreign.png")])
            .unwrap();
        let outside = store.session_dir("foreign").join(&foreign[0].path);
        let paths = [
            format!("attachments/../../foreign/{}", foreign[0].path),
            outside.to_string_lossy().into_owned(),
            own[0].path.replace('/', "\\"),
            format!("{}:stream", own[0].path),
            foreign[0].path.clone(),
        ];
        let rejected = paths.map(|path| AttachmentRef {
            path,
            mime_type: "image/png".into(),
            name: "rejected.png".into(),
        });
        assert_eq!(store.load_attachments("own", &rejected).1, rejected.len());
        assert_eq!(store.load_attachments("../foreign", &foreign).1, 1);

        let own_file = store.session_dir("own").join(&own[0].path);
        fs::remove_file(&own_file).unwrap();
        fs::create_dir(&own_file).unwrap();
        assert_eq!(store.load_attachments("own", &own).1, 1);

        #[cfg(unix)]
        {
            fs::remove_dir(&own_file).unwrap();
            std::os::unix::fs::symlink(outside, own_file).unwrap();
            assert_eq!(store.load_attachments("own", &own).1, 1);
        }
    }
}
