use std::{collections::BTreeSet, fs};

use clap::Command;
use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use regex::Regex;

use super::{surface::runtime_extension_doc_commands, tests::workspace_root, Cli};

fn unknown_references<'a>(
    markdown: &'a str,
    reference: &Regex,
    cli: &Command,
    extensions: &BTreeSet<String>,
) -> Vec<(usize, &'a str)> {
    let mut failures = Vec::new();
    let mut in_code_block = false;
    for (event, range) in Parser::new(markdown).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
            Event::End(TagEnd::CodeBlock) => in_code_block = false,
            Event::Code(_) | Event::Text(_) if in_code_block || matches!(event, Event::Code(_)) => {
                for captures in reference.captures_iter(&markdown[range.clone()]) {
                    let name = &captures["command"];
                    let unknown = match cli.find_subcommand(name) {
                        None => !extensions.contains(name),
                        Some(command) => captures.name("child").is_some_and(|child| {
                            // If clap accepts a positional here, this word need not be a verb.
                            command.has_subcommands()
                                && command.find_subcommand(child.as_str()).is_none()
                                && command.get_positionals().next().is_none()
                        }),
                    };
                    if unknown {
                        let invocation = captures.name("invocation").unwrap();
                        let offset = range.start + invocation.start();
                        let line = markdown[..offset]
                            .bytes()
                            .filter(|&byte| byte == b'\n')
                            .count()
                            + 1;
                        failures.push((line, invocation.as_str()));
                    }
                }
            }
            _ => {}
        }
    }
    failures
}

#[test]
fn documented_commands_exist_in_live_cli() {
    let mut cli = Cli::command_with_scoped_lab_args();
    cli.build();
    let extensions = runtime_extension_doc_commands();
    // Match command words, not repository paths, placeholders or version strings.
    let reference = Regex::new(
        r"(?m)(?:^|[^\w./<-])(?P<invocation>homeboy[ \t]+(?P<command>[a-z][a-z0-9-]*)(?:[ \t]+(?P<child>[a-z][a-z0-9-]*))?)(?:$|[^\w./-])",
    )
    .unwrap();
    for (markdown, expected) in [
        ("homeboy is a CLI", None),
        ("`homeboy config get retention`", None),
        ("`homeboy review my-component`", None),
        ("`homeboy trace compare before.json after.json`", None),
        ("`homeboy wp plugin list`", None),
        (
            "`homeboy not-a-command`",
            Some((1, "homeboy not-a-command")),
        ),
        (
            "~~~sh\nhomeboy config path\nhomeboy rig matrix\n~~~",
            Some((3, "homeboy rig matrix")),
        ),
    ] {
        assert_eq!(
            unknown_references(markdown, &reference, &cli, &extensions),
            expected.into_iter().collect::<Vec<_>>(),
            "{markdown}"
        );
    }

    let root = workspace_root();
    let mut paths = vec![root.join("README.md")];
    paths.extend(
        glob::glob(root.join("docs/**/*.md").to_str().unwrap())
            .unwrap()
            .map(|path| path.expect("failed to walk docs"))
            .filter(|path| path != &root.join("docs/changelog.md")),
    );
    paths.sort();

    let mut failures = Vec::new();
    for path in paths {
        let relative_path = path.strip_prefix(&root).unwrap().display();
        let markdown = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {relative_path}: {error}"));
        failures.extend(
            unknown_references(&markdown, &reference, &cli, &extensions)
                .into_iter()
                .map(|(line, invocation)| {
                    format!("{relative_path}:{line}: unknown command in `{invocation}`")
                }),
        );
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}
