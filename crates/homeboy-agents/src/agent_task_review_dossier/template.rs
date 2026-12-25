use super::*;
use std::path::Path;

/// GitHub's single-template locations, in precedence order. Sort entries so
/// case variants have deterministic precedence even on case-sensitive disks.
fn discover(worktree: &Path) -> Option<String> {
    for directory in [".github", "docs", ""] {
        let Ok(entries) = std::fs::read_dir(worktree.join(directory)) else {
            continue;
        };
        let mut paths = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path.file_name().is_some_and(|name| {
                        name.to_string_lossy()
                            .eq_ignore_ascii_case("pull_request_template.md")
                    })
            })
            .collect::<Vec<_>>();
        paths.sort();
        if let Some(text) = paths
            .first()
            .and_then(|path| std::fs::read_to_string(path).ok())
        {
            return Some(text);
        }
    }
    None
}

/// Render against the candidate checkout, not the controller repository.
pub fn render_review_dossier_for_worktree(
    dossier: &AgentTaskReviewDossier,
    profile: &AgentTaskReviewProfile,
    worktree: &Path,
) -> String {
    match discover(worktree) {
        Some(template) => render_template(&dossier.publishable(), &template),
        None => render_review_dossier(dossier, profile),
    }
}

fn heading(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let text = line.trim_start_matches('#');
    (text.len() != line.len() && text.starts_with(' '))
        .then(|| text.trim().trim_end_matches('#').trim())
}

// Deliberately small vocabulary: repositories own the headings and order;
// Homeboy only knows the kinds of review data it can supply.
fn section_content(
    dossier: &AgentTaskReviewDossier,
    title: &str,
    verification_rendered: &mut bool,
    relationships_rendered: &mut bool,
) -> Option<String> {
    let words = title.to_ascii_lowercase();
    let words = words
        .split(|c: char| !c.is_alphanumeric())
        .collect::<Vec<_>>();
    let has = |keywords: &[&str]| words.iter().any(|word| keywords.contains(word));
    if has(&["checklist"]) {
        None
    } else if has(&["ai", "artificial"]) {
        dossier.ai_assistance.used.then(|| {
            render_ai_disclosure(&dossier.ai_assistance)
                .split_once('\n')
                .expect("AI disclosure has a heading")
                .1
                .to_string()
        })
    } else if has(&["issue", "issues", "tracker", "links"]) {
        let relationships = if *relationships_rendered {
            String::new()
        } else {
            *relationships_rendered = true;
            render_source_relationships(&dossier.source_relationships)
        };
        let links = render_evidence(
            &dossier
                .evidence
                .iter()
                .filter(|item| item.url.is_some())
                .cloned()
                .collect::<Vec<_>>(),
        );
        Some(
            [relationships, links]
                .into_iter()
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n"),
        )
    } else if has(&["test", "testing", "verification"]) {
        // Testing and Verification headings can both appear in a template;
        // emit the results (and their evidence anchors) only once.
        if *verification_rendered {
            return None;
        }
        let verification = render_verification(dossier);
        *verification_rendered = verification.is_some();
        Some(
            [verification, render_manual_test_steps(dossier)]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("\n\n"),
        )
    } else if has(&["summary", "changes", "description"]) {
        Some(format!(
            "{}\n\n{}",
            render_summary(dossier),
            bullets(&dossier.what_changed)
        ))
    } else {
        None
    }
}

fn checked_boxes(dossier: &AgentTaskReviewDossier, lines: &[&str]) -> Vec<String> {
    static BOX: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"^\s*(?:[-*+]|\d+[.)])\s+\[[ xX]\]\s+(.+)$").expect("valid checkbox regex")
    });
    lines
        .iter()
        .filter_map(|line| {
            let captures = BOX.captures(line)?;
            let label = captures[1].trim();
            let check = dossier
                .template_checks
                .iter()
                .find(|check| check.label.trim() == label && !check.evidence.trim().is_empty())?;
            let label = prose(label);
            let evidence = prose(&single_line_prose(&check.evidence));
            (!label.trim().is_empty() && !evidence.trim().is_empty())
                .then(|| format!("- [x] {label} — {evidence}"))
        })
        .collect()
}

fn render_template(dossier: &AgentTaskReviewDossier, template: &str) -> String {
    let template = strip_html_comments(template);
    let lines = template.lines().collect::<Vec<_>>();
    let mut output = Vec::new();
    let mut verification_rendered = false;
    let mut relationships_rendered = false;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        let title = heading(line);
        index += usize::from(title.is_some());
        let end = (index..lines.len())
            .find(|&i| heading(lines[i]).is_some())
            .unwrap_or(lines.len());
        let content = title
            .and_then(|title| {
                section_content(
                    dossier,
                    title,
                    &mut verification_rendered,
                    &mut relationships_rendered,
                )
            })
            .filter(|text| !text.trim().is_empty());
        let checks = checked_boxes(dossier, &lines[index..end]);
        if content.is_some() || !checks.is_empty() {
            if title.is_some() {
                output.extend([line.to_string(), String::new()]);
            }
            if let Some(content) = content {
                output.extend([content, String::new()]);
            }
            if !checks.is_empty() {
                output.extend([checks.join("\n"), String::new()]);
            }
        }
        index = end;
    }
    if !relationships_rendered && !dossier.source_relationships.is_empty() {
        output.extend([
            render_source_relationships(&dossier.source_relationships),
            String::new(),
        ]);
    }
    // A template without a verification heading must still show actual gate
    // outcomes, not just the candidate identifiers in the Cook run block.
    if !verification_rendered {
        if !dossier.verified_commands.is_empty() {
            if let Some(verification) = render_verification(dossier) {
                output.extend([String::new(), "## Verification".into(), verification]);
            }
        } else if dossier.cook_run.is_some() {
            output.push(String::new());
            output.extend(render_cook_run(dossier));
        }
    }
    output.join("\n").trim_end().to_string() + "\n"
}
