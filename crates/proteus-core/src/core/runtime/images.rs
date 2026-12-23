use std::{
    io::Write,
    path::{Path, PathBuf},
};

use crate::domain::{ImageRef, MAX_IMAGE_BYTES, MAX_INPUT_IMAGES, UserMessageInput};
use crate::model_standard::{CanonicalMessage, ContentPart, MessageRole};
use anyhow::{Result, ensure};

#[derive(Clone)]
pub(super) struct ImageStore {
    root: PathBuf,
}

pub(super) struct PreparedImageInput {
    text: String,
    decoded: Vec<DecodedImage>,
}

struct DecodedImage {
    name: String,
    mime_type: String,
    bytes: Vec<u8>,
}

impl ImageStore {
    pub(super) fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub(super) fn validate_input(input: &UserMessageInput) -> Result<()> {
        ensure!(
            input.text.len() <= 256 * 1024,
            "user message exceeds 256 KiB"
        );
        ensure!(
            !input.images.is_empty() || !input.text.trim().is_empty(),
            "user message is empty"
        );
        ensure!(
            input.images.len() <= MAX_INPUT_IMAGES,
            "at most 4 images are allowed"
        );
        Ok(())
    }

    pub(super) fn decode(input: UserMessageInput) -> Result<PreparedImageInput> {
        let mut decoded = Vec::new();
        let mut total = 0;
        for image in input.images {
            let bytes = image.decode()?;
            total += bytes.len();
            ensure!(
                total <= MAX_IMAGE_BYTES,
                "attached images exceed 5 MiB in total"
            );
            decoded.push(DecodedImage {
                name: image.name,
                mime_type: image.mime_type,
                bytes,
            });
        }
        Ok(PreparedImageInput {
            text: input.text,
            decoded,
        })
    }

    pub(super) fn admit(&self, input: PreparedImageInput) -> Result<CanonicalMessage> {
        let mut parts = Vec::new();
        std::fs::create_dir_all(&self.root)?;
        for image in input.decoded {
            let id = crate::digest_hex::sha256(&image.bytes);
            let path = self.root.join(&id);
            if !path.exists() {
                write_image_file(&self.root, &path, &id, &image.bytes)?;
            }
            let path = std::fs::canonicalize(path)?;
            parts.push(image_part(id, path, image.name, image.mime_type));
        }
        Ok(user_message(input.text, parts))
    }

    pub(super) async fn admit_to_session(
        input: PreparedImageInput,
        store: &crate::core::SessionStore,
    ) -> Result<CanonicalMessage> {
        let mut parts = Vec::new();
        for image in input.decoded {
            let (id, path) = store.put_blob(image.bytes).await?;
            parts.push(image_part(id, path, image.name, image.mime_type));
        }
        Ok(user_message(input.text, parts))
    }

    fn read(&self, id: &str) -> Result<Vec<u8>> {
        ensure!(
            id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid image id"
        );
        Ok(std::fs::read(self.root.join(id))?)
    }
}

fn write_image_file(root: &Path, target: &Path, id: &str, bytes: &[u8]) -> std::io::Result<()> {
    let mut builder = tempfile::Builder::new();
    // Preserve the previous File::create permissions, including the umask.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    let prefix = format!(".{id}-");
    let mut temporary = builder.prefix(&prefix).tempfile_in(root)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    // Drop the tempfile part of PersistError immediately on a failed rename,
    // not when the caller eventually frees its reported error.
    temporary.persist(target).map_err(|error| error.error)?;
    std::fs::File::open(root)?.sync_all()
}

// Filesystem and SessionStore admission have distinct durability policies,
// but project the same accepted attachments into the user message.
fn image_part(id: String, path: PathBuf, name: String, mime_type: String) -> ContentPart {
    ContentPart::Image {
        image: ImageRef {
            id,
            name,
            mime_type,
            path,
        },
    }
}

fn user_message(text: String, mut parts: Vec<ContentPart>) -> CanonicalMessage {
    if !text.is_empty() {
        parts.push(ContentPart::Text { text });
    }
    CanonicalMessage::new(MessageRole::User, parts)
}

impl super::AgentRuntime {
    pub fn image_bytes(&self, id: &str) -> Result<(Vec<u8>, &'static str)> {
        let bytes = if let Some(store) = &self.session.session_store {
            store.read_blob_by_hash(id.to_owned(), MAX_IMAGE_BYTES as u64)?
        } else {
            self.services.images.read(id)?
        };
        let mime = crate::domain::image_mime_type(&bytes)
            .ok_or_else(|| anyhow::anyhow!("invalid stored image"))?;
        Ok((bytes, mime))
    }

    pub async fn run_input(
        &self,
        input: UserMessageInput,
        cancellation: crate::contracts::CancellationToken,
    ) -> Result<crate::domain::AgentOutput> {
        self.run_input_completion(input, cancellation)
            .await?
            .into_result()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn image_publish_keeps_regular_create_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let expected = root.path().join("regular");
        std::fs::File::create(&expected).unwrap();
        let image = root.path().join("image");
        write_image_file(root.path(), &image, "image", b"complete").unwrap();
        let mode = |path| std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode(&image), mode(&expected));
    }

    #[test]
    fn failed_publish_removes_uncommitted_image_but_preserves_existing_destination() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("image");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("existing"), b"keep").unwrap();
        let error = write_image_file(root.path(), &target, "image", b"uncommitted image bytes")
            .unwrap_err();
        // Keep the error alive while inspecting the directory.
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            1,
            "{error}"
        );
        assert_eq!(std::fs::read(target.join("existing")).unwrap(), b"keep");
        let next = root.path().join("next");
        write_image_file(root.path(), &next, "next", b"complete").unwrap();
        assert_eq!(std::fs::read(next).unwrap(), b"complete");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
    }
}
