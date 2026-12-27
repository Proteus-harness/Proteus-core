use super::*;

fn text(value: impl Into<String>) -> ContentBlock {
    ContentBlock::Text(TextContent::new(value.into()))
}

fn link() -> ContentBlock {
    serde_json::from_str(
        r#"{"type":"resource_link","name":"файл 🦀","uri":"file:///tmp/note.txt"}"#,
    )
    .unwrap()
}

#[test]
fn multipart_prompt_moves_a_large_leading_owner_without_spare_capacity() {
    let tail = "\nфайл 🦀 (file:///tmp/note.txt)\n\n next\t";
    let contents = "多🦀 ".repeat(16_384);
    let mut leading = String::with_capacity(contents.len() + tail.len());
    leading.push_str(&contents);
    let donor = leading.as_ptr();
    let result = prompt_text(vec![text(leading), link(), text(""), text(" next\t")]).unwrap();
    assert_eq!(result, contents + tail);
    assert_eq!(result.as_ptr(), donor);
    assert_eq!(result.len(), result.capacity());
}

#[test]
fn multipart_prompt_does_not_keep_an_oversized_donor() {
    let mut leading = String::with_capacity(512 * 1024);
    leading.push_str(&"x".repeat(64 * 1024));
    let result = prompt_text(vec![text(leading), text("🐌")]).unwrap();
    assert!(result.starts_with(&"x".repeat(64 * 1024)));
    assert!(result.ends_with("\n🐌"));
    assert_eq!(result.len(), result.capacity());
}

#[test]
fn multipart_prompt_preflights_all_blocks_and_keeps_the_same_validation_order() {
    let unsupported =
        serde_json::from_str(r#"{"type":"image","data":"aGVsbG8=","mimeType":"image/png"}"#)
            .unwrap();
    let error = prompt_text(vec![text(" ".repeat(64 * 1024)), unsupported]).unwrap_err();
    assert_eq!(
        serde_json::to_value(error).unwrap()["data"],
        "unsupported prompt content; use text or resource_link"
    );
    let error = prompt_text(vec![text(" ".repeat(64 * 1024)), text("\t\n")]).unwrap_err();
    assert_eq!(
        serde_json::to_value(error).unwrap()["data"],
        "prompt must not be empty"
    );
}
