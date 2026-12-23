//! Native prompt inputs carry a data URI, while inbox rows carry bare base64.
//! Neither the optional source URL nor a file name is a path to open.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use proteus_contracts::domain::{
    ImageAttachment, MAX_IMAGE_BYTES, MAX_INPUT_IMAGES, image_mime_type,
};
use serde_json::{Value, json};
use std::fmt::Write;

// Same bound as ImageStore::validate_input, including expanded text files.
const MAX_TEXT: usize = 256 * 1024;

pub(super) fn parse(input: &Value, text: &mut String) -> Result<(Vec<ImageAttachment>, Value)> {
    let mut files = Vec::new();
    let images = parse_files(input, text, Some(&mut files))?;
    Ok((images, Value::Array(files)))
}

/// An existing inbox item needs the validated prompt, not another inbox copy.
pub(super) fn parse_for_delivery(input: &Value, text: &mut String) -> Result<Vec<ImageAttachment>> {
    parse_files(input, text, None)
}

fn parse_files(
    input: &Value,
    text: &mut String,
    mut payload: Option<&mut Vec<Value>>,
) -> Result<Vec<ImageAttachment>> {
    let files = match input.get("files") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(files)) => files,
        _ => bail!("Ожидался список вложений"),
    };
    ensure!(
        files.len() <= MAX_INPUT_IMAGES,
        "Допускается до четырёх вложений"
    );
    let mut remaining = MAX_IMAGE_BYTES;
    let mut images = Vec::new();
    if let Some(payload) = &mut payload {
        payload.reserve_exact(files.len());
    }
    let mut extra = String::new();

    for file in files {
        let (mime, bytes) = inline(file, remaining)?;
        remaining = remaining
            .checked_sub(bytes.len())
            .context("Вложения превышают 5 МиБ")?;
        let mut item = json!({"source":{"type":"inline"}});
        metadata(file, &mut item)?;
        let name = item["name"].as_str().unwrap_or("attachment");
        let image = if mime.starts_with("image/")
            || (mime == "application/octet-stream" && image_mime_type(&bytes).is_some())
        {
            let image = ImageAttachment::from_bytes(name.to_owned(), &bytes).map_err(|_| {
                anyhow::anyhow!("Изображение не распознано. Поддерживаются PNG, JPEG, GIF и WebP")
            })?;
            ensure!(
                mime == image.mime_type
                    || mime == "application/octet-stream"
                    || (mime == "image/jpg" && image.mime_type == "image/jpeg"),
                "Формат изображения не совпадает с его содержимым"
            );
            Some(image)
        } else {
            ensure!(
                mime.starts_with("text/")
                    || mime.ends_with("+json")
                    || mime.ends_with("+xml")
                    || matches!(
                        mime.as_str(),
                        "application/json"
                            | "application/xml"
                            | "application/javascript"
                            | "application/yaml"
                            | "application/toml"
                            | "application/octet-stream"
                    ),
                "Прикрепите текст или изображение"
            );
            let source = std::str::from_utf8(&bytes).context("Ожидался текст UTF-8")?;
            ensure!(
                !source.contains('\0') && image_mime_type(&bytes).is_none(),
                "Ожидался текстовый файл"
            );
            ensure!(
                text.len() + extra.len() + source.len() + name.len() <= MAX_TEXT,
                "Сообщение с файлами превышает 256 КиБ"
            );
            let longest = source
                .as_bytes()
                .split(|c| *c != b'\x60')
                .map(<[u8]>::len)
                .max()
                .unwrap_or(0);
            let fence = "\x60".repeat(3.max(longest + 1));
            write!(
                extra,
                "\n\nФайл {}\n{fence}\n{source}\n{fence}",
                json!(name)
            )
            .expect("writing to String cannot fail");
            ensure!(
                text.len() + extra.len() <= MAX_TEXT,
                "Сообщение с файлами превышает 256 КиБ"
            );
            None
        };
        if let Some(payload) = &mut payload {
            if let Some(image) = &image {
                item["mime"] = json!(image.mime_type);
                item["data"] = json!(image.data);
            } else {
                item["mime"] = json!(mime);
                item["data"] = json!(STANDARD.encode(bytes));
            }
            payload.push(item);
        }
        images.extend(image);
    }
    // A malformed later file must not partially expand the previous ones.
    text.push_str(&extra);
    Ok(images)
}

fn inline(file: &Value, remaining: usize) -> Result<(String, Vec<u8>)> {
    let (mime, data, encoded) = match (file.get("uri"), file.get("data")) {
        (Some(Value::String(uri)), None) => {
            let (header, data) = uri
                .strip_prefix("data:")
                .and_then(|v| v.split_once(','))
                .context("Вложение должно содержать данные, а не ссылку")?;
            let mut parts = header.split(';');
            let mime = parts.next().unwrap_or_default();
            let mut encoded = false;
            for part in parts {
                if part.eq_ignore_ascii_case("base64") && !encoded {
                    encoded = true;
                } else {
                    ensure!(
                        !encoded && part.eq_ignore_ascii_case("charset=utf-8"),
                        "Неподдерживаемый формат вложения"
                    );
                }
            }
            let mime = match (mime, encoded) {
                ("", true) => "application/octet-stream",
                ("", false) => "text/plain",
                _ => mime,
            };
            (mime, data, encoded)
        }
        // Restored inbox data is already split into these two fields.
        (None, Some(Value::String(data))) => (
            file["mime"].as_str().context("Не указан тип вложения")?,
            data.as_str(),
            true,
        ),
        _ => bail!("Некорректные данные вложения"),
    };
    ensure!(
        mime.split_once('/')
            .is_some_and(|(kind, subtype)| !kind.is_empty()
                && !subtype.is_empty()
                && !subtype.contains('/'))
            && mime
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/.-+_".contains(&b)),
        "Некорректный тип вложения"
    );
    let bytes = if encoded {
        ensure!(
            data.len() <= remaining.div_ceil(3) * 4,
            "Вложения превышают 5 МиБ"
        );
        STANDARD
            .decode(data)
            .map_err(|_| anyhow::anyhow!("Некорректное вложение base64"))?
    } else {
        ensure!(
            data.len() <= remaining.min(MAX_TEXT) * 3,
            "Слишком большой текстовый файл"
        );
        percent_encoding::percent_decode_str(data).collect()
    };
    Ok((mime.to_ascii_lowercase(), bytes))
}

fn metadata(file: &Value, item: &mut Value) -> Result<()> {
    for key in ["name", "description"] {
        if !file[key].is_null() {
            let field = file[key]
                .as_str()
                .context("Некорректное описание вложения")?;
            item[key] = json!(crate::text::printable(field));
        }
    }
    let mention = &file["mention"];
    if !mention.is_null() {
        let start = mention["start"]
            .as_f64()
            .context("Нет начала отметки вложения")?;
        let end = mention["end"]
            .as_f64()
            .context("Нет конца отметки вложения")?;
        ensure!(
            start >= 0. && end >= start && start.fract() == 0. && end.fract() == 0.,
            "Некорректная отметка вложения"
        );
        let label = mention["text"]
            .as_str()
            .context("Нет текста отметки вложения")?;
        item["mention"] = json!({"start":mention["start"],"end":mention["end"],
            "text":crate::text::printable(label)});
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

    #[test]
    fn pasted_image_uses_only_the_captured_bytes_and_round_trips_the_inbox_shape() {
        let mention = json!({"start":0,"end":9,"text":"[Image 1]"});
        let input = json!({"files":[{
            "uri":format!("data:image/png;base64,{PNG}"), "name":"clipboard",
            "source":{"type":"uri","uri":"file:///not-read/example.png"}, "mention":mention,
            "description":"Example",
        }]});
        let mut text = "[Image 1]".to_owned();
        let (images, files) = parse(&input, &mut text).unwrap();
        assert_eq!(text, "[Image 1]");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime_type, "image/png");
        assert_eq!(images[0].decode().unwrap(), STANDARD.decode(PNG).unwrap());
        assert_eq!(
            files,
            json!([{"data":PNG,"mime":"image/png","name":"clipboard",
            "source":{"type":"inline"},"mention":mention,"description":"Example"}])
        );
        let mut empty = String::new();
        let (again, echoed) = parse(&json!({"files":files}), &mut empty).unwrap();
        assert_eq!(again, images);
        assert_eq!(echoed, files);
        assert!(empty.is_empty());
        assert_eq!(
            parse_for_delivery(&json!({"files":echoed}), &mut empty).unwrap(),
            images
        );
        assert!(empty.is_empty());
        let unnamed = json!({"files":[{"uri":format!("data:;base64,{PNG}")}]});
        assert_eq!(
            parse(&unnamed, &mut empty).unwrap().1[0]["mime"],
            "image/png"
        );
    }

    #[test]
    fn mixed_text_and_images_keep_the_order_and_close_the_longest_fence() {
        let source = "Привет\n\x60\x60\x60\nмир";
        let data = STANDARD.encode(source);
        let input = json!({"files":[
            {"uri":format!("data:text/plain;charset=UTF-8;base64,{data}"),"name":"hello.txt"},
            {"uri":format!("data:image/png;base64,{PNG}")},
            {"uri":"data:text/plain,a%20b%2Bc"},
        ]});
        let mut text = "Read".to_owned();
        let (images, files) = parse(&input, &mut text).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(files[0]["data"], data);
        assert_eq!(files[1]["data"], PNG);
        assert_eq!(files[2]["data"], STANDARD.encode("a b+c"));
        let fence = "\x60".repeat(4);
        assert!(text.starts_with(&format!(
            "Read\n\nФайл \"hello.txt\"\n{fence}\n{source}\n{fence}"
        )));
        assert!(text.contains("a b+c"));
    }

    #[test]
    fn invalid_or_external_data_is_rejected_without_logging_the_uri_or_partial_edits() {
        for uri in [
            "file:///private-token",
            "https://example.invalid/private-token",
            "data:image/png;base64,private-token",
            "data:application/pdf;base64,YQ==",
            "data:text/plain;base64,/w==",
            "data:text/plain;base64,AA==",
        ] {
            let mut text = "initial".to_string();
            let input = json!({"files":[{"uri":"data:,hello"},{"uri":uri}]});
            let error = parse(&input, &mut text).unwrap_err();
            let delivery_error = parse_for_delivery(&input, &mut text).unwrap_err();
            assert_eq!(format!("{error:#}"), format!("{delivery_error:#}"));
            assert!(!format!("{error:#}").contains("private-token"));
            assert_eq!(text, "initial");
        }
        for file in [
            json!({"uri":format!("data:image/jpeg;base64,{PNG}")}),
            json!({"uri":"data:,one","data":"dHdv","mime":"text/plain"}),
            json!({"uri":"data:,one","mention":{"start":3,"end":1,"text":"x"}}),
        ] {
            assert!(parse(&json!({"files":[file]}), &mut String::new()).is_err());
        }
    }

    #[test]
    fn limits_are_checked_before_admission() {
        let empty = parse(&json!({}), &mut String::new()).unwrap();
        assert!(empty.0.is_empty());
        assert_eq!(empty.1, json!([]));
        let files = vec![json!({"uri":"data:,a"}); MAX_INPUT_IMAGES + 1];
        assert!(parse(&json!({"files":files}), &mut String::new()).is_err());
        assert!(inline(&json!({"uri":"data:text/plain;base64,YWJjZGVm"}), 2).is_err());
        let mut full = "a".repeat(MAX_TEXT - 1);
        assert!(parse(&json!({"files":[{"uri":"data:,x"}]}), &mut full).is_err());
        assert_eq!(full.len(), MAX_TEXT - 1);
    }
}
