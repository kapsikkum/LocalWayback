//! Plain-language wording for run states and errors.
//!
//! The database keeps short machine reasons; people see these sentences.

use crate::model::{CrawlRun, RunStatus, StopReason};

/// One short line saying where a run stands.
pub fn headline(run: &CrawlRun) -> &'static str {
    match run.status {
        RunStatus::Queued => "Waiting to start",
        RunStatus::Running => "Saving pages",
        RunStatus::Paused => "Paused",
        RunStatus::Done if run.counters().new_captures + run.counters().revisits == 0 => {
            "Finished, nothing new saved"
        }
        RunStatus::Done => "Finished",
        RunStatus::Failed => "Failed",
        RunStatus::Aborted => match run.stop_reason() {
            Some(StopReason::BudgetPages) => "Stopped at the page limit",
            Some(StopReason::BudgetBytes) => "Stopped at the size limit",
            Some(StopReason::BudgetTime) => "Stopped at the time limit",
            Some(StopReason::KillSwitch) => "Stopped, the crawler was turned off",
            _ => "Stopped by hand",
        },
    }
}

/// What a stored error or skip reason means and, where there is one, what to
/// do about it. Unknown text is returned unchanged, so nothing is hidden.
pub fn reason(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let has = |needle: &str| lower.contains(needle);
    let plain = if has("robots_disallow") {
        "The site's robots.txt asks crawlers not to save this."
    } else if has("is blocklisted by the operator") {
        "This site is on your block list."
    } else if has("denies access")
        || has("robots.txt returned 401")
        || has("robots.txt returned 403")
    {
        "The site refuses crawlers: it would not hand over its robots.txt."
    } else if has("crawl target rejected") {
        "This address is on a private network, which the crawler may not reach."
    } else if has("robots.txt fetch failed")
        || has("robots deferred")
        || has("robots.txt returned")
        || has("robots.txt retry")
    {
        "The site did not answer when asked for its robots.txt. It is asked three times over a few minutes before the page is given up. Check the address if you typed it by hand."
    } else if has("page_limit") {
        "Left out: the page limit was reached."
    } else if has("inside revisit interval") {
        "Not downloaded again: a recent copy is already saved."
    } else if has("already archived") {
        "Not downloaded again: a copy is already saved."
    } else if has("host circuit open") || has("circuit open for") {
        "Waiting: the site failed several times in a row, so it is left alone for a while."
    } else if has("host daily byte cap") {
        "Waiting: today's download limit for this site was reached."
    } else if has("host page cap") {
        "Waiting: the page limit for one site was reached."
    } else if has("error sending request") || has("dns") || has("failed to lookup") {
        "The site could not be reached. Check the address, or try again later."
    } else if has("redirects") && has("more than") {
        "The address redirects too many times."
    } else if let Some(status) = lower
        .split_once("document returned ")
        .map(|(_, rest)| rest.trim())
    {
        return format!(
            "The address answered with an error ({status}), so there was no list of pages to read."
        );
    } else if let Some(status) = lower.strip_prefix("page answered ") {
        return format!("The site answered with an error page ({status}).");
    } else {
        return text
            .strip_prefix("invalid crawl request: ")
            .unwrap_or(text)
            .to_string();
    };
    plain.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_reasons_become_sentences_and_unknown_ones_survive() {
        assert!(reason("robots_disallow").contains("robots.txt asks"));
        assert!(reason("http error for x: document returned 404").contains("(404)"));
        assert!(reason("robots deferred: robots.txt fetch failed: x").contains("three times"));
        assert!(reason("page answered 404").contains("error page (404)"));
        assert_eq!(reason("disk on fire"), "disk on fire");
    }
}
