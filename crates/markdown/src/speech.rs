use crate::parser::PARSE_OPTIONS;
use futures::io::AsyncWriteExt;
use gpui::{AppContext, Context, Task};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use settings::SettingsStore;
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
        .unwrap_or_else(|| vec!["react".into(), "speak".into(), "--stdin".into()]);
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
