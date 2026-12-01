//! Turn an ACP prompt into the hya turn it admits: a slash command when it
//! names one of the session's commands, otherwise a prompt with its images.
use agent_client_protocol::{Error, Result, v1::schema as acp};
use base64::Engine as _;
use hya_api::v2 as pb;
use std::fmt::Write as _;

pub(super) fn turn(
    blocks: Vec<acp::ContentBlock>,
    commands: &[String],
) -> Result<pb::create_turn_request::Kind> {
    let mut text = String::new();
    let mut attachments = Vec::new();
    for block in blocks {
        match block {
            acp::ContentBlock::Text(chunk) => text.push_str(&chunk.text),
            acp::ContentBlock::ResourceLink(link) => {
                let _ = write!(text, " [{}]({}) ", link.name, link.uri);
            }
            acp::ContentBlock::Image(image) => {
                let name = image.uri.as_deref().map_or_else(
                    || format!("image-{}", attachments.len() + 1),
                    |uri| file_name(uri).to_owned(),
                );
                attachments.push(attachment(name, image.mime_type, &image.data, image.uri)?);
            }
            acp::ContentBlock::Resource(resource) => match resource.resource {
                acp::EmbeddedResourceResource::TextResourceContents(resource) => {
                    let _ = write!(
                        text,
                        "\n<resource uri=\"{}\">\n{}\n</resource>\n",
                        resource.uri, resource.text
                    );
                }
                acp::EmbeddedResourceResource::BlobResourceContents(blob)
                    if blob
                        .mime_type
                        .as_deref()
                        .is_some_and(|mime| mime.starts_with("image/")) =>
                {
                    attachments.push(attachment(
                        file_name(&blob.uri).to_owned(),
                        blob.mime_type.unwrap_or_default(),
                        &blob.blob,
                        Some(blob.uri),
                    )?);
                }
                _ => {
                    return Err(Error::invalid_params()
                        .data("only text and image resources can be embedded".to_owned()));
                }
            },
            _ => {
                return Err(
                    Error::invalid_params().data("audio prompts are not supported".to_owned())
                );
            }
        }
    }
    if attachments.is_empty()
        && let Some((command, arguments)) = command(&text, commands)
    {
        return Ok(pb::create_turn_request::Kind::Command(pb::CommandTurn {
            command: command.to_owned(),
            arguments: arguments.to_owned(),
            ..Default::default()
        }));
    }
    Ok(pb::create_turn_request::Kind::Prompt(pb::PromptTurn {
        text,
        attachments,
    }))
}

/// `/name args` naming one of `commands`.
fn command<'a>(text: &'a str, commands: &[String]) -> Option<(&'a str, &'a str)> {
    let rest = text.trim_start().strip_prefix('/')?;
    let (name, arguments) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    commands
        .iter()
        .any(|known| known == name)
        .then(|| (name, arguments.trim()))
}

fn attachment(
    name: String,
    mime: String,
    data: &str,
    uri: Option<String>,
) -> Result<pb::PromptAttachment> {
    let data = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| Error::invalid_params().data(format!("image data: {error}")))?;
    Ok(pb::PromptAttachment {
        name,
        mime,
        data,
        path: uri
            .as_deref()
            .and_then(|uri| uri.strip_prefix("file://"))
            .unwrap_or_default()
            .to_owned(),
    })
}

fn file_name(uri: &str) -> &str {
    uri.rsplit('/').next().unwrap_or(uri)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> acp::ContentBlock {
        acp::ContentBlock::Text(acp::TextContent::new(text))
    }

    #[test]
    fn a_known_slash_command_becomes_a_command_turn() {
        let commands = ["review".to_owned()];
        let Ok(pb::create_turn_request::Kind::Command(command)) =
            turn(vec![text("/review  src/lib.rs ")], &commands)
        else {
            panic!("expected a command turn");
        };
        assert_eq!(
            (command.command.as_str(), command.arguments.as_str()),
            ("review", "src/lib.rs")
        );
        assert!(matches!(
            turn(vec![text("/unknown x")], &commands),
            Ok(pb::create_turn_request::Kind::Prompt(_))
        ));
    }

    #[test]
    fn images_and_embedded_text_reach_the_prompt() {
        let image = acp::ContentBlock::Image(
            acp::ImageContent::new("aGk=", "image/png").uri("file:///w/shot.png".to_owned()),
        );
        let resource = acp::ContentBlock::Resource(acp::EmbeddedResource::new(
            acp::EmbeddedResourceResource::TextResourceContents(acp::TextResourceContents::new(
                "fn main() {}",
                "file:///w/main.rs",
            )),
        ));
        let Ok(pb::create_turn_request::Kind::Prompt(prompt)) =
            turn(vec![text("look"), image, resource], &[])
        else {
            panic!("expected a prompt turn");
        };
        assert!(
            prompt
                .text
                .contains("<resource uri=\"file:///w/main.rs\">\nfn main() {}\n")
        );
        assert_eq!(prompt.attachments.len(), 1);
        assert_eq!(prompt.attachments[0].name, "shot.png");
        assert_eq!(prompt.attachments[0].path, "/w/shot.png");
        assert_eq!(prompt.attachments[0].data, b"hi");
    }
}
