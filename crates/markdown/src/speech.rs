use crate::parser::PARSE_OPTIONS;
use futures::io::AsyncWriteExt;
use gpui::{AppContext, Context, Task};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use settings::SettingsStore;
use std::{ffi::OsString, path::Path};
use util::command::{Stdio, new_command};

pub const ERROR: &str =
    "Could not speak Markdown. Check markdown_preview.speak_command in user settings.";

/// Parse each chunk independently so an unclosed fence cannot swallow the next message.
/// Read inline code, image descriptions and table cells. Skip fenced and indented
/// code, raw HTML blocks and metadata. Selection speech uses the rendered capture.
pub fn rendered_text(source: &str) -> String {
    let mut result = String::new();
    let mut skip = false;
    for event in Parser::new_ext(
        source,
        PARSE_OPTIONS | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS,
    ) {
        match event {
            Event::Start(Tag::CodeBlock(_) | Tag::MetadataBlock(_) | Tag::HtmlBlock) => skip = true,
            Event::End(TagEnd::CodeBlock | TagEnd::MetadataBlock(_) | TagEnd::HtmlBlock) => {
                skip = false
            }
            _ if skip => {}
            Event::Text(s) | Event::Code(s) => result.push_str(&s),
            Event::InlineHtml(tag)
                if ["<br>", "<br/>", "<br />"]
                    .iter()
                    .any(|br| tag.eq_ignore_ascii_case(br)) =>
            {
                result.push('\n')
            }
            Event::SoftBreak
            | Event::HardBreak
            | Event::Rule
            | Event::End(
                TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::TableCell | TagEnd::Item,
            ) => result.push('\n'),
            _ => {}
        }
    }
    result.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The view owns the task. Dropping it cancels the pending stdin write or
/// status wait and drops the kill-on-drop child, without calling completion.
pub fn start<V: 'static>(
    text: String,
    finish: impl FnOnce(&mut V, bool, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> Task<()> {
    // Never run a command supplied by a project settings file.
    let command = cx
        .global::<SettingsStore>()
        .raw_user_settings()
        .and_then(|s| s.content.markdown_preview.as_ref())
        .and_then(|s| s.speak_command.clone())
        .unwrap_or_else(|| {
            let program = default_program(std::env::var_os("PATH"), util::paths::home_dir());
            vec![program, "speak".into(), "--stdin".into()]
        });
    let job = cx.background_spawn(async move { pipe(&command, &text).await });
    cx.spawn(async move |view, cx| {
        let failed = job.await.is_err();
        if let Some(view) = view.upgrade() {
            view.update(cx, |view, cx| {
                finish(view, failed, cx);
                cx.notify();
            });
        }
    })
}

/// `cargo install` puts `react` in `~/.cargo/bin`, which the login shell that
/// supplies the app's PATH does not always include.
fn default_program(path: Option<OsString>, home: &Path) -> String {
    let on_path = path.is_some_and(|path| {
        std::env::split_paths(&path).any(|directory| directory.join("react").is_file())
    });
    let installed = home.join(".cargo/bin/react");
    match installed.to_str() {
        Some(installed_path) if !on_path && installed.is_file() => installed_path.to_owned(),
        _ => "react".to_owned(),
    }
}

async fn pipe(command: &[String], text: &str) -> std::io::Result<()> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| std::io::Error::other("empty speech command"))?;
    let mut child = new_command(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("missing stdin"))?;
    stdin.write_all(text.as_bytes()).await?;
    drop(stdin);
    if !child.status().await?.success() {
        return Err(std::io::Error::other("speech command failed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rendered_chunks() {
        let chunks = [
            "# **First** [site](https://example.org)<br>next &amp; `code`\n\n```rs\nsecret",
            "![diagram](asset.png)\n\n|A|B|\n|-|-|\n|ไทย|two|",
        ];
        assert_eq!(
            chunks.map(rendered_text).join("\n\n"),
            "First site next & code\n\ndiagram A B ไทย two"
        );
        assert_eq!(
            rendered_text("---\ntitle: hidden\n---\n\nVisible"),
            "Visible"
        );
    }

    #[test]
    fn default_program_falls_back_to_cargo_bin() {
        let home = tempfile::tempdir().expect("temporary home");
        let cargo_bin = home.path().join(".cargo/bin");
        let elsewhere = home.path().join("elsewhere");
        std::fs::create_dir_all(&cargo_bin).expect("cargo bin");
        std::fs::create_dir_all(&elsewhere).expect("other directory");
        let path = Some(elsewhere.clone().into_os_string());

        assert_eq!(default_program(path.clone(), home.path()), "react");

        let installed = cargo_bin.join("react");
        std::fs::write(&installed, "").expect("installed react");
        assert_eq!(
            default_program(path.clone(), home.path()),
            installed.to_string_lossy()
        );
        assert_eq!(
            default_program(None, home.path()),
            installed.to_string_lossy()
        );

        std::fs::write(elsewhere.join("react"), "").expect("react on PATH");
        assert_eq!(default_program(path, home.path()), "react");
    }

    #[cfg(unix)]
    #[test]
    fn stdin_and_failures() {
        futures::executor::block_on(async {
            let command = ["/usr/bin/grep", "-Fx", "$(false) * ไทย"].map(str::to_owned);
            pipe(&command, "$(false) * ไทย")
                .await
                .expect("literal stdin and EOF");
            assert!(pipe(&command, "different").await.is_err());
            assert!(pipe(&[], "ignored").await.is_err());
            assert!(
                pipe(&["/missing/zed-speech-command".into()], "ignored")
                    .await
                    .is_err()
            );
        });
    }
}
