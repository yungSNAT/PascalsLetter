pub mod diff_cmd;
pub mod gh_cmd;
pub mod git_cmd;
pub mod glab_cmd;
pub mod gt_cmd;
mod markdown;

fn format_list(heading: &str, lines: &[String], limit: usize, slug: &str) -> String {
    let mut out = format!("{heading}\n");
    for line in lines.iter().take(limit) {
        out.push_str(line);
        out.push('\n');
    }
    if lines.len() > limit {
        out.push_str(&format!("  … +{} more\n", lines.len() - limit));
        if let Some(hint) =
            crate::core::tee::force_tee_tail_hint(&lines.join("\n"), slug, limit + 1)
        {
            out.push_str(&format!("  {hint}\n"));
        }
    }
    out
}
