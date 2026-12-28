use std::{
    io::Write,
    path::{Path, PathBuf},
};

use crate::contracts::StorageBlobRef;
use crate::domain::{
    ImageAttachment, ImageRef, MAX_IMAGE_BYTES, MAX_INPUT_IMAGES, UserMessageInput,
};
use crate::model_standard::{CanonicalMessage, ContentPart, MessageRole};
use anyhow::{Result, ensure};

#[derive(Clone)]
pub(super) struct ImageStore {
    root: PathBuf,
}

pub(super) struct PreparedImageInput<T> {
    text: String,
    images: Vec<PreparedImage<T>>,
}

struct PreparedImage<T> {
    name: String,
    mime_type: String,
    payload: T,
}

pub(super) struct SessionImageBlob {
    data_base64: String,
    expected: StorageBlobRef,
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
        // The accepted body is kept verbatim. A visible scalar already proves
        // the text is nonempty, without scanning any trailing padding.
        ensure!(
            !input.images.is_empty() || !input.text.trim_start().is_empty(),
            "user message is empty"
        );
        ensure!(
            input.images.len() <= MAX_INPUT_IMAGES,
            "at most 4 images are allowed"
        );
        Ok(())
    }

    fn prepare<T>(
        input: UserMessageInput,
        mut payload: impl FnMut(&mut ImageAttachment) -> Result<(T, usize)>,
    ) -> Result<PreparedImageInput<T>> {
        let mut images = Vec::with_capacity(input.images.len());
        let mut total = 0;
        for mut image in input.images {
            let (payload, bytes) = payload(&mut image)?;
            total += bytes;
            ensure!(
                total <= MAX_IMAGE_BYTES,
                "attached images exceed 5 MiB in total"
            );
            images.push(PreparedImage {
                name: image.name,
                mime_type: image.mime_type,
                payload,
            });
        }
        Ok(PreparedImageInput {
            text: input.text,
            images,
        })
    }

    pub(super) fn decode(input: UserMessageInput) -> Result<PreparedImageInput<Vec<u8>>> {
        Self::prepare(input, |image| {
            let bytes = image.decode()?;
            let len = bytes.len();
            Ok((bytes, len))
        })
    }

    pub(super) fn prepare_for_session(
        input: UserMessageInput,
    ) -> Result<PreparedImageInput<SessionImageBlob>> {
        Self::prepare(input, |image| {
            let (len, sha256) = match session_image_digest(image) {
                Some(facts) => facts,
                None => {
                    // Short inputs need no chunked path. Malformed large ones
                    // still get the established decoder's full-input errors.
                    let bytes = image.decode()?;
                    (bytes.len(), crate::digest_hex::sha256(&bytes))
                }
            };
            let expected = StorageBlobRef {
                sha256,
                bytes: u64::try_from(len)?,
            };
            Ok((
                SessionImageBlob {
                    data_base64: std::mem::take(&mut image.data),
                    expected,
                },
                len,
            ))
        })
    }

    pub(super) fn admit(&self, input: PreparedImageInput<Vec<u8>>) -> Result<CanonicalMessage> {
        let mut parts = Vec::new();
        std::fs::create_dir_all(&self.root)?;
        for image in input.images {
            let id = crate::digest_hex::sha256(&image.payload);
            let path = self.root.join(&id);
            if !path.exists() {
                write_image_file(&self.root, &path, &id, &image.payload)?;
            }
            let path = std::fs::canonicalize(path)?;
            parts.push(image_part(id, path, image.name, image.mime_type));
        }
        Ok(user_message(input.text, parts))
    }

    pub(super) async fn admit_to_session(
        input: PreparedImageInput<SessionImageBlob>,
        store: &crate::core::SessionStore,
    ) -> Result<CanonicalMessage> {
        let mut parts = Vec::new();
        for image in input.images {
            let (id, path) = store
                .put_blob(image.payload.data_base64, image.payload.expected)
                .await?;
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

#[inline(never)]
fn session_image_digest(image: &ImageAttachment) -> Option<(usize, String)> {
    use base64::{
        Engine as _,
        engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    };
    use ring::digest::{Context, SHA256};

    const CHUNK: usize = 64 * 1024;
    if !(CHUNK..=MAX_IMAGE_BYTES.div_ceil(3) * 4).contains(&image.data.len()) {
        return None;
    }
    let mut buffer = [0; CHUNK / 4 * 3];
    let mut digest = Context::new(&SHA256);
    let mut len = 0;
    let mut chunks = image.data.as_bytes().chunks(CHUNK).peekable();
    while let Some(chunk) = chunks.next() {
        // Nonterminal chunks are complete groups with no padding. Only the
        // final chunk can end in the already canonical STANDARD padding.
        let engine = if chunks.peek().is_some() {
            &STANDARD_NO_PAD
        } else {
            &STANDARD
        };
        let decoded = engine.decode_slice(chunk, &mut buffer).ok()?;
        let bytes = &buffer[..decoded];
        if len == 0 && crate::domain::image_mime_type(bytes) != Some(image.mime_type.as_str()) {
            return None;
        }
        len += decoded;
        digest.update(bytes);
    }
    (len <= MAX_IMAGE_BYTES).then(|| (len, crate::digest_hex::encode(digest.finish().as_ref())))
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
    use crate::domain::ImageAttachment;

    #[test]
    fn validated_session_images_keep_the_canonical_wire_and_its_allocation() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        let bodies = [
            b"\x89PNG\r\n\x1a\n".to_vec(),
            b"\xff\xd8\xffabc".to_vec(),
            b"GIF89ax".to_vec(),
        ];
        let input = UserMessageInput {
            text: "Image order".to_owned(),
            images: bodies
                .iter()
                .enumerate()
                .map(|(i, bytes)| {
                    ImageAttachment::from_bytes(format!("example-{i}"), bytes).unwrap()
                })
                .collect(),
        };
        let owners: Vec<_> = input
            .images
            .iter()
            .map(|image| image.data.as_ptr())
            .collect();
        let prepared = ImageStore::prepare_for_session(input).unwrap();
        assert_eq!(prepared.text, "Image order");
        for (i, (image, body)) in prepared.images.iter().zip(bodies).enumerate() {
            assert_eq!(image.name, format!("example-{i}"));
            assert_eq!(
                Some(image.mime_type.as_str()),
                crate::domain::image_mime_type(&body)
            );
            assert_eq!(image.payload.data_base64, STANDARD.encode(&body));
            assert_eq!(image.payload.data_base64.as_ptr(), owners[i]);
            assert_eq!(image.payload.expected.bytes, body.len() as u64);
            assert_eq!(
                image.payload.expected.sha256,
                crate::digest_hex::sha256(&body)
            );
        }
    }

    #[test]
    fn session_digest_matches_the_original_across_chunk_and_padding_boundaries() {
        for len in [
            48 * 1024 - 1,
            48 * 1024,
            48 * 1024 + 1,
            48 * 1024 + 2,
            MAX_IMAGE_BYTES,
        ] {
            let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
            bytes.resize(len, 0x61);
            let image = ImageAttachment::from_bytes("fixture.png".to_owned(), &bytes).unwrap();
            let digest = crate::digest_hex::sha256(&image.decode().unwrap());
            assert_eq!(session_image_digest(&image), Some((len, digest)));
        }
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.resize(48 * 1024 + 1, 0x61);
        let mut image = ImageAttachment::from_bytes("fixture.png".to_owned(), &bytes).unwrap();
        // Padding is valid only at the end of the entire input, not at a
        // complete Base64 group's boundary inside the input.
        image.data.replace_range(64 * 1024 - 2..64 * 1024, "==");
        let error = image.decode().unwrap_err();
        assert!(session_image_digest(&image).is_none());
        let input = UserMessageInput {
            text: String::new(),
            images: vec![image],
        };
        let observed = ImageStore::prepare_for_session(input)
            .err()
            .expect("not canonical");
        assert_eq!(format!("{observed:#}"), format!("{error:#}"));
    }

    #[test]
    fn session_preparation_cannot_forward_an_unvalidated_attachment() {
        let image =
            ImageAttachment::from_bytes("fixture.png".to_owned(), b"\x89PNG\r\n\x1a\n").unwrap();
        for changed in [
            ImageAttachment {
                data: image.data.trim_end_matches('=').to_owned(),
                ..image.clone()
            },
            ImageAttachment {
                data: "iVBORw0KGgp=".to_owned(),
                ..image.clone()
            },
            ImageAttachment {
                mime_type: "image/jpeg".to_owned(),
                ..image.clone()
            },
        ] {
            let input = UserMessageInput {
                text: String::new(),
                images: vec![image.clone(), changed],
            };
            let local = ImageStore::decode(input.clone())
                .err()
                .expect("invalid attachment");
            let session = ImageStore::prepare_for_session(input)
                .err()
                .expect("invalid attachment");
            assert_eq!(format!("{local:#}"), format!("{session:#}"));
        }
        let large = |size| {
            let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
            bytes.resize(size, 0);
            ImageAttachment::from_bytes("fixture.png".to_owned(), &bytes).unwrap()
        };
        let input = UserMessageInput {
            text: String::new(),
            images: vec![large(MAX_IMAGE_BYTES - 8), large(9)],
        };
        let error = ImageStore::prepare_for_session(input)
            .err()
            .expect("image total is one too many");
        assert_eq!(error.to_string(), "attached images exceed 5 MiB in total");
    }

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
