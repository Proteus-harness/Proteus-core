use anyhow::Result;
use proteus_contracts::domain::AgentOutput;
use serde_json::Value;

pub(super) fn repl_header(config: &Value) -> Result<String> {
    let profile = config_string(config, &["profile"])?;
    let model = config_model_label(config)?.unwrap_or("not selected");
    let cwd = config_string(config, &["cwd"])?;
    let mut modules = String::from("modules: ");
    for (index, (slot, id)) in config["modules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|module| Some((module["slot"].as_str()?, module["id"].as_str()?)))
        .enumerate()
    {
        if index != 0 {
            modules.push(' ');
        }
        modules.push_str(slot);
        modules.push('=');
        modules.push_str(id);
    }
    let mut tools = String::from("tools: ");
    for (index, tool) in config["tools_enabled"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .enumerate()
    {
        if index != 0 {
            tools.push_str(", ");
        }
        tools.push_str(tool);
    }
    let mut lines = vec![
        "Proteus REPL".to_owned(),
        "type a task, /help, or /exit".to_owned(),
        format!("profile: {profile}"),
        format!("model: {model}"),
        format!("cwd: {cwd}"),
        modules,
        tools,
    ];
    if let Some(session_dir) = config.get("session_dir").and_then(Value::as_str) {
        lines.push(format!("session: {session_dir}"));
    }
    Ok(small_block("Proteus", &lines))
}

pub(super) fn small_block(title: &str, lines: &[String]) -> String {
    // The REPL startup header has at most eight rows. Keep their character
    // counts locally so the padding pass need not scan their text again.
    let mut widths = [0; 8];
    let mut text_width = 72;
    let mut extra_bytes = 0;
    for (index, line) in lines.iter().enumerate() {
        let count = line.chars().count();
        if let Some(width) = widths.get_mut(index) {
            *width = count;
        }
        text_width = text_width.max(count);
        extra_bytes += line.len() - count;
    }
    let inner_width = text_width + 2;
    let right = inner_width.saturating_sub(title.chars().count() + 2);
    let frame_bytes = "╭  ╮\n╰╯".len()
        + title.len()
        + (right + inner_width) * '─'.len_utf8()
        + lines.len() * (text_width + "│  │\n".len())
        + extra_bytes;

    // Write directly into the exact frame; intermediate borders and
    // padding are not needed even for a wide tool catalogue.
    let mut rendered = String::with_capacity(frame_bytes);
    rendered.push_str("╭ ");
    rendered.push_str(title);
    rendered.push(' ');
    append_run(&mut rendered, "─", right);
    rendered.push_str("╮\n");
    for (index, line) in lines.iter().enumerate() {
        let width = widths
            .get(index)
            .copied()
            .unwrap_or_else(|| line.chars().count());
        rendered.push_str("│ ");
        rendered.push_str(line);
        append_run(&mut rendered, " ", text_width - width);
        rendered.push_str(" │\n");
    }
    rendered.push('╰');
    append_run(&mut rendered, "─", inner_width);
    rendered.push('╯');
    rendered
}

fn append_run(out: &mut String, unit: &str, count: usize) {
    if count == 0 {
        return;
    }
    let start = out.len();
    out.push_str(unit);
    let mut remaining = count - 1;
    let mut written = 1;
    while remaining != 0 {
        // The interval is wholly within the already written run. Each end
        // is on a character boundary because copies comprise whole units.
        let copy = written.min(remaining);
        out.extend_from_within(start..start + copy * unit.len());
        remaining -= copy;
        written += copy;
    }
}

/// Borrow complete UTF-8 chunks and mark the ones that flush and pause.
pub(super) fn assistant_output_chunks(text: &str) -> impl Iterator<Item = (&str, bool)> {
    // A Unicode scalar occupies 1..=4 UTF-8 bytes. Only the middle byte
    // range needs a character count to decide the display pace.
    let pace_count = match text.len() {
        0..=800 => 0,
        8_001.. => 2_001,
        _ => text.chars().count(),
    };
    let batch_size = if pace_count > 2_000 {
        32
    } else if pace_count > 800 {
        16
    } else {
        8
    };
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let boundary = rest
            .char_indices()
            .enumerate()
            .find_map(|(count, (offset, ch))| {
                (count + 1 == batch_size || ch == '\n').then_some(offset + ch.len_utf8())
            });
        let (chunk, tail) = rest.split_at(boundary.unwrap_or(rest.len()));
        rest = tail;
        Some((chunk, boundary.is_some()))
    })
}

// Keep only the configured fallback between prompts, not the full model and tool catalogs.
pub(super) fn initial_footer(config: Value) -> Result<(String, String)> {
    let label = config_model_label(&config)?.unwrap_or("not selected");
    let model = format!("model {label}");
    drop(config);
    let footer = format!("? for shortcuts    {model} · Context waiting");
    Ok((model, footer))
}

pub(super) fn footer_from_output(configured_model: &str, output: &AgentOutput) -> String {
    let reported = output_model(output);
    let model = reported.as_deref().unwrap_or(configured_model);
    let context = footer_context(output);
    let session = output
        .metadata
        .get("session_id")
        .and_then(Value::as_str)
        .map(short_id)
        .unwrap_or("unknown");
    format!("? for shortcuts    {model} · {context} · session {session}")
}

fn output_model(output: &AgentOutput) -> Option<String> {
    let model = output.metadata.get("model")?;
    let name = model
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| model.get("model").and_then(Value::as_str))?;
    Some(match model.get("provider").and_then(Value::as_str) {
        Some(provider) if !provider.is_empty() => format!("model {provider}/{name}"),
        _ => format!("model {name}"),
    })
}

fn config_model_label(config: &Value) -> Result<Option<&str>> {
    let model = config
        .get("model")
        .ok_or_else(|| anyhow::anyhow!("app-server config is missing model"))?;
    if model.is_null() {
        Ok(None)
    } else {
        config_string(config, &["model", "label"]).map(Some)
    }
}

fn config_string<'a>(config: &'a Value, path: &[&str]) -> Result<&'a str> {
    let mut value = config;
    for segment in path {
        value = value
            .get(*segment)
            .ok_or_else(|| anyhow::anyhow!("app-server config is missing {segment}"))?;
    }
    value.as_str().ok_or_else(|| {
        anyhow::anyhow!("app-server config field {} is not a string", path.join("."))
    })
}

fn footer_context(output: &AgentOutput) -> String {
    let context = output.metadata.get("context");
    let Some(tokens) = context
        .and_then(|context| context.get("token_estimate"))
        .and_then(Value::as_u64)
    else {
        return "Context unknown".to_owned();
    };
    let chunks = context
        .and_then(|context| context.get("chunks"))
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let chunk_word = if chunks == 1 { "chunk" } else { "chunks" };
    format!("Context {tokens} in · {chunks} {chunk_word}")
}

fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn terminal_frame_keeps_exact_unicode_width_bytes_and_padding() {
        fn previous(title: &str, lines: &[String]) -> String {
            let width = lines
                .iter()
                .map(|line| line.chars().count())
                .max()
                .unwrap_or_default()
                .max(72);
            let border = "─".repeat(width + 2);
            let padding = " ".repeat(width);
            let right = (width + 2).saturating_sub(title.chars().count() + 2);
            let mut rendered = format!("╭ {title} {}╮\n", &border[..right * '─'.len_utf8()]);
            for line in lines {
                rendered.push_str(&format!(
                    "│ {line}{} │\n",
                    &padding[..width - line.chars().count()]
                ));
            }
            rendered.push('╰');
            rendered.push_str(&border);
            rendered.push('╯');
            rendered
        }
        for n in [0, 1, 7, 8, 9, 24] {
            for wide in [0, 1, 71, 72, 73, 257, 4_096] {
                let lines: Vec<_> = (0..n)
                    .map(|i| {
                        if i % 7 == 2 {
                            "🦀a界".repeat(wide)
                        } else {
                            "字e\u{301}\t".repeat(i % 8)
                        }
                    })
                    .collect();
                for title in ["", "Proteus", "🦀e\u{301}", &"🦀x".repeat(128)] {
                    let got = small_block(title, &lines);
                    assert_eq!(got, previous(title, &lines));
                    assert_eq!(got.capacity(), got.len());
                }
            }
        }
    }

    #[test]
    fn assistant_chunks_keep_the_original_utf8_and_pause_boundaries() {
        fn previous(text: &str) -> Vec<(String, bool)> {
            let count = text.chars().count();
            let batch = if count > 2_000 {
                32
            } else if count > 800 {
                16
            } else {
                8
            };
            let mut chunks = Vec::new();
            let mut buffer = String::new();
            let mut buffered = 0;
            for ch in text.chars() {
                buffer.push(ch);
                buffered += 1;
                if buffered == batch || ch == '\n' {
                    chunks.push((std::mem::take(&mut buffer), true));
                    buffered = 0;
                }
            }
            if !buffer.is_empty() {
                chunks.push((buffer, false));
            }
            chunks
        }

        for count in [0, 1, 7, 8, 9, 16, 32, 799, 800, 801, 2_000, 2_001, 8_193] {
            for pattern in ["a", "🦀", "é界🦀\u{301}", "\n", "x\n🦀\r\n\0"] {
                let text: String = pattern.chars().cycle().take(count).collect();
                let actual = assistant_output_chunks(&text).collect::<Vec<_>>();
                let expected = previous(&text);
                assert!(
                    actual.iter().copied().eq(expected
                        .iter()
                        .map(|(chunk, paced)| (chunk.as_str(), *paced))),
                    "{count} {pattern:?}"
                );
                let mut offset = 0;
                for (chunk, _) in actual {
                    assert_eq!(chunk.as_ptr(), text.as_bytes()[offset..].as_ptr());
                    offset += chunk.len();
                }
                assert_eq!(offset, text.len());
            }
        }
    }

    #[test]
    fn context_footer_omits_percentage_without_an_authoritative_window() {
        assert_eq!(footer_context(&AgentOutput::text("ok")), "Context unknown");
        let output = AgentOutput::new(
            "ok",
            json!({"context":{"token_estimate":100000,"chunks":2}}),
        );
        assert_eq!(footer_context(&output), "Context 100000 in · 2 chunks");
    }

    #[test]
    fn header_keeps_valid_module_and_tool_labels_in_order() {
        let config = json!({
            "profile":"check", "model":null, "cwd":"/workspace",
            "modules":[{"slot":"model","id":"fake"}, null, {"slot":"missing"},
                       {"slot":"","id":"вид"}, {"slot":"model","id":"fake"}],
            "tools_enabled":["", 1, "read", "見る", "read"]
        });
        let header = repl_header(&config).unwrap();
        assert!(header.contains("│ modules: model=fake =вид model=fake "));
        assert!(header.contains("│ tools: , read, 見る, read "));
    }

    #[test]
    fn model_free_config_opens_header_and_both_footer_paths() {
        let config = json!({"profile":"check", "model":null, "cwd":"/workspace"});
        assert!(
            repl_header(&config)
                .unwrap()
                .contains("model: not selected")
        );
        let (configured, footer) = initial_footer(config).unwrap();
        assert!(footer.contains("model not selected"));
        assert!(
            footer_from_output(&configured, &AgentOutput::text("checked"))
                .contains("model not selected")
        );
    }

    #[test]
    fn present_model_is_kept_and_malformed_model_remains_an_error() {
        let config = json!({"profile":"chat", "model":{"label":"fake/test"}, "cwd":"/workspace"});
        assert!(repl_header(&config).unwrap().contains("model: fake/test"));
        let (configured, footer) = initial_footer(config).unwrap();
        assert!(footer.contains("model fake/test"));
        assert_eq!(configured, "model fake/test");
        let reported = AgentOutput::new(
            "ok",
            json!({"model":{"provider":"other","name":"override"}}),
        );
        assert!(footer_from_output(&configured, &reported).contains("model other/override"));
        assert!(
            footer_from_output(&configured, &AgentOutput::text("done")).contains("model fake/test")
        );
        for model in [json!({}), json!(false), json!("fake/test")] {
            assert!(config_model_label(&json!({"model":model})).is_err());
        }
    }
}
