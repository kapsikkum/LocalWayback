//! Fixtures for the content shard: git, torrents, export, ingest, upload.
//!
//! Plain `serde::Serialize` values with no I/O. Each screen's shape survives
//! the later swap from fixtures to repository calls, so templates do not
//! change when the data source does. One fixture field deliberately contains
//! markup (`<script>…`) to prove askama escaping is on.

use serde::Serialize;

#[derive(Serialize)]
pub struct Label {
    pub text: &'static str,
    pub dot: &'static str,
}

#[derive(Serialize)]
pub struct RepoSnapshot {
    pub date: &'static str,
    pub sha: &'static str,
    pub size: &'static str,
    pub selected: bool,
}

#[derive(Serialize)]
pub struct TreeEntry {
    pub name: &'static str,
    pub dir: bool,
    pub message: &'static str,
    pub date: &'static str,
}

#[derive(Serialize)]
pub struct ThreadRow {
    pub kind: &'static str, // issue | closed | merged | issue-closed
    pub title: &'static str,
    pub number: &'static str,
    pub labels: Vec<Label>,
    pub by_line: &'static str,
    pub state_kind: &'static str,
    pub state_label: &'static str,
    pub comments: u32,
    pub updated: &'static str,
    pub selected: bool,
    pub gone: bool,
    pub href: &'static str,
}

#[derive(Serialize)]
pub struct CommitRow {
    pub message: &'static str,
    pub by: &'static str,
    pub date: &'static str,
    pub sha: &'static str,
    pub has_diff: bool,
}

#[derive(Serialize)]
pub struct Replica {
    pub tier: &'static str,
    pub icon: &'static str,
    pub verified_at: &'static str,
}

#[derive(Serialize)]
pub struct GitRepo {
    pub source: &'static str,
    pub owner: &'static str,
    pub repo: &'static str,
    pub description: &'static str,
    pub language: &'static str,
    pub licence: &'static str,
    pub stars: &'static str,
    pub branches: &'static str,
    pub snapshot_date: &'static str,
    pub snapshot_time: &'static str,
    pub head: &'static str,
    pub checked: &'static str,
    pub head_message: &'static str,
    pub head_by: &'static str,
    pub head_date: &'static str,
    pub tabs: Tabs,
    pub snapshots: Vec<RepoSnapshot>,
    pub tree: Vec<TreeEntry>,
    pub readme_code: &'static str,
    pub readme_note: &'static str,
    pub readme_issue: &'static str,
    pub threads: Vec<ThreadRow>,
    pub commits: Vec<CommitRow>,
    pub replicas: Vec<Replica>,
}

#[derive(Serialize)]
pub struct Tabs {
    pub commits: u32,
    pub issues: u32,
    pub pulls: u32,
    pub releases: u32,
    pub wiki: u32,
}

#[derive(Serialize)]
pub struct Attachment {
    pub name: &'static str,
    pub size: &'static str,
    pub note: &'static str,
    pub replicas: &'static str,
}

#[derive(Serialize)]
pub struct IssueEvent {
    pub kind: &'static str, // comment | label | assignee | pr | merge | close
    pub actor: &'static str,
    pub initial: &'static str,
    pub when: &'static str,
    pub body: &'static str,
    pub role_text: &'static str,
    pub role_dot: &'static str,
    pub labels: Vec<Label>,
    pub sha: &'static str,
    pub link_title: &'static str,
    pub link_href: &'static str,
    pub attachments: Vec<Attachment>,
}

#[derive(Serialize)]
pub struct Issue {
    pub source: &'static str,
    pub owner: &'static str,
    pub repo: &'static str,
    pub number: u32,
    pub title: &'static str,
    pub state_kind: &'static str,
    pub state_label: &'static str,
    pub opened_by: &'static str,
    pub opened_on: &'static str,
    pub closed_on: &'static str,
    pub comment_count: u32,
    pub snapshot_date: &'static str,
    pub snapshot_time: &'static str,
    pub snapshot_sha: &'static str,
    pub upstream: &'static str,
    pub events: Vec<IssueEvent>,
    pub attachments: Vec<Attachment>,
    pub participants: Vec<&'static str>,
    pub milestone: &'static str,
    pub linked_number: &'static str,
    pub linked_sha: &'static str,
    pub event_count: u32,
}

#[derive(Serialize)]
pub struct PrEvent {
    pub kind: &'static str, // comment | note | review | merge
    pub actor: &'static str,
    pub initial: &'static str,
    pub when: &'static str,
    pub body: &'static str,
    pub status_kind: &'static str,
    pub status_label: &'static str,
    pub attach_name: &'static str,
    pub attach_size: &'static str,
}

#[derive(Serialize)]
pub struct Check {
    pub name: &'static str,
    pub kind: &'static str,
    pub label: &'static str,
    pub log: &'static str,
    pub log_href: &'static str,
}

#[derive(Serialize)]
pub struct ChangedFile {
    pub path: &'static str,
    pub add: u32,
    pub del: u32,
}

#[derive(Serialize)]
pub struct Person {
    pub role: &'static str,
    pub name: &'static str,
}

#[derive(Serialize)]
pub struct PullRef {
    pub number: &'static str,
    pub text: &'static str,
}

#[derive(Serialize)]
pub struct Pull {
    pub source: &'static str,
    pub owner: &'static str,
    pub repo: &'static str,
    pub number: u32,
    pub title: &'static str,
    pub state_kind: &'static str,
    pub state_label: &'static str,
    pub author: &'static str,
    pub opened: &'static str,
    pub merged: &'static str,
    pub branch: &'static str,
    pub snapshot_date: &'static str,
    pub base_sha: &'static str,
    pub head_sha: &'static str,
    pub events: Vec<PrEvent>,
    pub checks: Vec<Check>,
    pub files: Vec<ChangedFile>,
    pub labels: Vec<Label>,
    pub people: Vec<Person>,
    pub refs: Vec<PullRef>,
}

#[derive(Serialize)]
pub struct Asset {
    pub name: &'static str,
    pub size: &'static str,
    pub sha: &'static str,
    pub origin_kind: &'static str,
    pub origin_tip: &'static str,
    pub state_kind: &'static str,
    pub state_label: &'static str,
    pub downloadable: bool,
    pub torrent_hash: &'static str,
}

#[derive(Serialize)]
pub struct Release {
    pub tag: &'static str,
    pub show_sha: bool,
    pub state_kind: &'static str,
    pub state_label: &'static str,
    pub body: &'static str,
    pub footer: &'static str,
    pub assets: Vec<Asset>,
}

#[derive(Serialize)]
pub struct Releases {
    pub owner: &'static str,
    pub repo: &'static str,
    pub items: Vec<Release>,
}

#[derive(Serialize)]
pub struct WikiNav {
    pub name: &'static str,
    pub current: bool,
}

#[derive(Serialize)]
pub struct WikiCommit {
    pub sha: &'static str,
    pub message: &'static str,
    pub author: &'static str,
    pub date: &'static str,
}

#[derive(Serialize)]
pub struct Wiki {
    pub owner: &'static str,
    pub repo: &'static str,
    pub title: &'static str,
    pub lead: &'static str,
    pub body_title: &'static str,
    pub body_lead: &'static str,
    pub code: &'static str,
    pub note: &'static str,
    pub last_edit: &'static str,
    pub captured: &'static str,
    pub pages: Vec<WikiNav>,
    pub history: Vec<WikiCommit>,
    pub snapshot: &'static str,
    pub page_count: u32,
}

#[derive(Serialize)]
pub struct Stat {
    pub label: &'static str,
    pub figure: &'static str,
    pub delta: &'static str,
}

#[derive(Serialize)]
pub struct FacetItem {
    pub name: &'static str,
    pub count: &'static str,
    pub on: bool,
}

#[derive(Serialize)]
pub struct Facet {
    pub name: &'static str,
    pub items: Vec<FacetItem>,
}

#[derive(Serialize)]
pub struct TorrentRow {
    pub hash: &'static str,
    pub name: &'static str,
    pub short: &'static str,
    pub origin_kind: &'static str,
    pub origin_tip: &'static str,
    pub size: &'static str,
    pub files: u32,
    pub pct: u8,
    pub availability: &'static str,
    pub state_kind: &'static str,
    pub state_label: &'static str,
}

#[derive(Serialize)]
pub struct Discovery {
    pub time: &'static str,
    pub name: &'static str,
    pub size: &'static str,
    pub files: u32,
    pub kind: &'static str,
    pub label: &'static str,
}

#[derive(Serialize)]
pub struct TorrentIndex {
    pub stats: Vec<Stat>,
    pub facets: Vec<Facet>,
    pub rows: Vec<TorrentRow>,
    pub discoveries: Vec<Discovery>,
}

#[derive(Serialize)]
pub struct TFile {
    pub idx: &'static str,
    pub name: &'static str,
    pub kind: &'static str,
    pub size: &'static str,
    pub state_kind: &'static str,
    pub state_label: &'static str,
    pub partial: bool,
}

#[derive(Serialize)]
pub struct Dedupe {
    pub path: &'static str,
    pub origin_kind: &'static str,
    pub origin_tip: &'static str,
}

#[derive(Serialize)]
pub struct Peer {
    pub addr: &'static str,
    pub client: &'static str,
    pub down: &'static str,
    pub left: &'static str,
}

#[derive(Serialize)]
pub struct TorrentDetail {
    pub hash: &'static str,
    pub short: &'static str,
    pub name: &'static str,
    pub size: &'static str,
    pub file_count: u32,
    pub discovered: &'static str,
    pub availability: &'static str,
    pub availability_pct: u8,
    pub partial: bool,
    pub files: Vec<TFile>,
    pub pieces: Vec<&'static str>,
    pub held_pieces: &'static str,
    pub total_pieces: &'static str,
    pub failed_pieces: u32,
    pub piece_length: &'static str,
    pub dedupe: Vec<Dedupe>,
    pub dedupe_count: u32,
    pub dedupe_saved: &'static str,
    pub fetch_bytes: &'static str,
    pub trackers: Vec<&'static str>,
    pub webseed: &'static str,
    pub peers: Vec<Peer>,
    pub hash_v2: &'static str,
    pub created_by: &'static str,
    pub private: &'static str,
    pub fetch_allowed: bool,
    pub seed_allowed: bool,
}

#[derive(Serialize)]
pub struct EFormat {
    pub name: &'static str,
    pub hint: &'static str,
    pub checked: bool,
}

#[derive(Serialize)]
pub struct Kv {
    pub key: &'static str,
    pub value: &'static str,
}

#[derive(Serialize)]
pub struct ExportRun {
    pub name: &'static str,
    pub meta: &'static str,
    pub kind: &'static str,
    pub label: &'static str,
}

#[derive(Serialize)]
pub struct Export {
    pub scopes: Vec<&'static str>,
    pub formats: Vec<EFormat>,
    pub manifest: &'static str,
    pub estimates: Vec<Kv>,
    pub recent: Vec<ExportRun>,
}

#[derive(Serialize)]
pub struct IaRow {
    pub item: &'static str,
    pub files: &'static str,
    pub bytes: &'static str,
    pub torrent: &'static str,
    pub verify_kind: &'static str,
    pub verify_label: &'static str,
}

#[derive(Serialize)]
pub struct IngestTorrentRow {
    pub short: &'static str,
    pub name: &'static str,
    pub size: &'static str,
    pub have: &'static str,
    pub action_kind: &'static str,
    pub action_label: &'static str,
}

#[derive(Serialize)]
pub struct FolderRow {
    pub kind: &'static str,
    pub label: &'static str,
    pub files: u32,
    pub bytes: &'static str,
}

#[derive(Serialize)]
pub struct Ingest {
    pub ia_rows: Vec<IaRow>,
    pub torrent_rows: Vec<IngestTorrentRow>,
    pub folder_rows: Vec<FolderRow>,
}

#[derive(Serialize)]
pub struct Tag {
    pub ns: &'static str,
    pub value: &'static str,
}

#[derive(Serialize)]
pub struct UploadFile {
    pub name: &'static str,
    pub meta: &'static str,
    pub thumb: &'static str,
    pub fallback_icon: bool,
    pub kind: &'static str, // uploading | new | duplicate | similar | waiting
    pub status_kind: &'static str,
    pub status_label: &'static str,
    pub pct: u8,
    pub blake3: &'static str,
    pub duplicate_title: &'static str,
    pub duplicate_meta: &'static str,
    pub similar_note: &'static str,
    pub similar_size: &'static str,
    pub wait_note: &'static str,
}

#[derive(Serialize)]
pub struct Upload {
    pub files: Vec<UploadFile>,
    pub file_count: u32,
    pub total_size: &'static str,
    pub file_meta: &'static str,
    pub description: &'static str,
    pub title: &'static str,
    pub tags: Vec<Tag>,
    pub footer: &'static str,
    pub stored_count: u32,
    pub skipped: u32,
    pub saved: &'static str,
}

pub struct ContentState {
    pub repo: GitRepo,
    pub issue: Issue,
    pub pull: Pull,
    pub releases: Releases,
    pub wiki: Wiki,
    pub index: TorrentIndex,
    pub torrents: Vec<TorrentDetail>,
    pub export: Export,
    pub ingest: Ingest,
    pub upload: Upload,
}

pub fn label(text: &'static str, dot: &'static str) -> Label {
    Label { text, dot }
}

fn pieces(total: usize, held: usize, failed: usize) -> Vec<&'static str> {
    let mut out = Vec::with_capacity(total);
    for i in 0..total {
        if i < held {
            out.push("");
        } else if i < held.saturating_add(failed) {
            out.push("fail");
        } else {
            out.push("miss");
        }
    }
    out
}

pub fn state() -> ContentState {
    ContentState {
        repo: git_repo(),
        issue: git_issue(),
        pull: pull_request(),
        releases: releases(),
        wiki: wiki(),
        index: torrent_index(),
        torrents: torrent_details(),
        export: export(),
        ingest: ingest(),
        upload: upload(),
    }
}

fn git_repo() -> GitRepo {
    GitRepo {
        source: "github",
        owner: "mrk-dev",
        repo: "zinepress",
        description: "Impose a PDF into printable signatures for folding and stapling, from the command line. Fixture probe: <script>alert('lw-xss')</script>",
        language: "Python",
        licence: "MIT licence",
        stars: "482 stars at capture",
        branches: "3 branches, 9 tags",
        snapshot_date: "2026-11-28",
        snapshot_time: "02:14",
        head: "a41f9c2",
        checked: "2026-12-03 02:14",
        head_message: "Release 0.6.1",
        head_by: "mrk-dev",
        head_date: "2026-11-27",
        tabs: Tabs {
            commits: 214,
            issues: 31,
            pulls: 12,
            releases: 9,
            wiki: 6,
        },
        snapshots: vec![
            RepoSnapshot {
                date: "2026-11-28",
                sha: "a41f9c2",
                size: "3.1 MiB",
                selected: true,
            },
            RepoSnapshot {
                date: "2026-10-28",
                sha: "7be03d1",
                size: "3.0 MiB",
                selected: false,
            },
            RepoSnapshot {
                date: "2026-09-28",
                sha: "51fd6b8",
                size: "2.9 MiB",
                selected: false,
            },
            RepoSnapshot {
                date: "2026-08-28",
                sha: "51fd6b8",
                size: "2.9 MiB",
                selected: false,
            },
        ],
        tree: vec![
            TreeEntry {
                name: ".github",
                dir: true,
                message: "Add CI workflow",
                date: "2024-02-11",
            },
            TreeEntry {
                name: "docs",
                dir: true,
                message: "Document the signature layout",
                date: "2026-03-14",
            },
            TreeEntry {
                name: "src/zinepress",
                dir: true,
                message: "Pad to a multiple of four before imposing (#47)",
                date: "2026-10-02",
            },
            TreeEntry {
                name: "tests",
                dir: true,
                message: "Add regression test for 12 page zine",
                date: "2026-10-02",
            },
            TreeEntry {
                name: ".gitignore",
                dir: false,
                message: "Ignore build output",
                date: "2024-02-09",
            },
            TreeEntry {
                name: "LICENSE",
                dir: false,
                message: "Initial commit",
                date: "2024-02-09",
            },
            TreeEntry {
                name: "README.md",
                dir: false,
                message: "Release 0.6.1",
                date: "2026-11-27",
            },
            TreeEntry {
                name: "pyproject.toml",
                dir: false,
                message: "Release 0.6.1",
                date: "2026-11-27",
            },
        ],
        readme_code: "zinepress impose static-bloom-07.pdf --sheet a4 --out static-bloom-07.print.pdf",
        readme_note: "Page counts that are not a multiple of four are padded with blanks at the back.",
        readme_issue: "42",
        threads: vec![
            ThreadRow {
                kind: "merged",
                title: "Pad to a multiple of four before imposing",
                number: "#47",
                labels: vec![label("bug", "dot-git")],
                by_line: "pull request by jlin",
                state_kind: "none",
                state_label: "merged",
                comments: 3,
                updated: "2026-10-02",
                selected: false,
                gone: false,
                href: "#",
            },
            ThreadRow {
                kind: "issue-closed",
                title: "Imposition order is wrong when the page count is not divisible by 4",
                number: "#42",
                labels: vec![label("bug", "dot-git"), label("pdf", "dot-ia")],
                by_line: "opened by tomasz-r",
                state_kind: "none",
                state_label: "closed",
                comments: 5,
                updated: "2026-10-02",
                selected: true,
                gone: false,
                href: "/git/github/mrk-dev/zinepress/issues/42",
            },
            ThreadRow {
                kind: "issue",
                title: "Support A5 output on A4 sheets",
                number: "#39",
                labels: vec![label("enhancement", "dot-warc")],
                by_line: "opened by pagefold",
                state_kind: "ok",
                state_label: "open",
                comments: 4,
                updated: "2026-09-11",
                selected: false,
                gone: false,
                href: "#",
            },
            ThreadRow {
                kind: "issue",
                title: "Crash on password-protected PDFs",
                number: "#31",
                labels: vec![label("bug", "dot-git")],
                by_line: "opened by kestrel",
                state_kind: "ok",
                state_label: "open",
                comments: 2,
                updated: "2026-07-30",
                selected: false,
                gone: false,
                href: "#",
            },
            ThreadRow {
                kind: "issue-closed",
                title: "Paths with spaces fail on Windows",
                number: "#36",
                labels: vec![label("bug", "dot-git")],
                by_line: "opened by pagefold",
                state_kind: "none",
                state_label: "closed",
                comments: 5,
                updated: "2026-05-04",
                selected: false,
                gone: false,
                href: "#",
            },
            ThreadRow {
                kind: "issue",
                title: "Duplicate of #19",
                number: "#24",
                labels: vec![],
                by_line: "last snapshot kept, no longer on GitHub",
                state_kind: "warn",
                state_label: "vanished upstream",
                comments: 1,
                updated: "2025-02-17",
                selected: false,
                gone: true,
                href: "#",
            },
        ],
        commits: vec![
            CommitRow {
                message: "Release 0.6.1",
                by: "mrk-dev",
                date: "2026-11-27",
                sha: "a41f9c2",
                has_diff: false,
            },
            CommitRow {
                message: "Pad to a multiple of four before imposing (#47)",
                by: "jlin",
                date: "2026-10-02",
                sha: "7be03d1",
                has_diff: true,
            },
            CommitRow {
                message: "Add regression test for 12 page zine",
                by: "mrk-dev",
                date: "2026-10-02",
                sha: "c9120ae",
                has_diff: false,
            },
            CommitRow {
                message: "Handle landscape source pages",
                by: "mrk-dev",
                date: "2026-08-19",
                sha: "51fd6b8",
                has_diff: false,
            },
            CommitRow {
                message: "Bump pypdf to 5.1",
                by: "dependabot",
                date: "2026-06-30",
                sha: "e03a77c",
                has_diff: false,
            },
            CommitRow {
                message: "Document the signature layout",
                by: "mrk-dev",
                date: "2026-03-14",
                sha: "2d4f90b",
                has_diff: false,
            },
        ],
        replicas: vec![
            Replica {
                tier: "nvme-hot",
                icon: "i-hard-drive",
                verified_at: "2026-12-03 03:10",
            },
            Replica {
                tier: "nas-warm",
                icon: "i-server",
                verified_at: "2026-12-03 03:14",
            },
            Replica {
                tier: "s3-cold",
                icon: "i-cloud",
                verified_at: "2026-11-29 22:41",
            },
        ],
    }
}

fn git_issue() -> Issue {
    Issue {
        source: "github",
        owner: "mrk-dev",
        repo: "zinepress",
        number: 42,
        title: "Imposition order is wrong when the page count is not divisible by 4",
        state_kind: "none",
        state_label: "closed",
        opened_by: "tomasz-r",
        opened_on: "2026-09-21",
        closed_on: "2026-10-02",
        comment_count: 5,
        snapshot_date: "2026-11-28",
        snapshot_time: "02:19",
        snapshot_sha: "a41f9c2",
        upstream: "github.com/mrk-dev/zinepress/issues/42",
        event_count: 10,
        attachments: vec![
            Attachment {
                name: "bad-order-10pp.pdf",
                size: "1.2 MiB",
                note: "github.com/user-attachments/files/…",
                replicas: "3 of 3",
            },
            Attachment {
                name: "expected.png",
                size: "84 KiB",
                note: "github.com/user-attachments/assets/…",
                replicas: "3 of 3",
            },
            Attachment {
                name: "fixed-order-10pp.pdf",
                size: "1.2 MiB",
                note: "github.com/user-attachments/files/…",
                replicas: "3 of 3",
            },
        ],
        participants: vec!["T", "M", "J"],
        milestone: "0.6.1",
        linked_number: "#47",
        linked_sha: "7be03d1",
        events: vec![
            IssueEvent {
                kind: "comment",
                actor: "tomasz-r",
                initial: "T",
                when: "2026-09-21 09:14",
                body: "I imposed a 10 page zine and pages 9 and 10 ended up at the front of the stack instead of the back. A 12 page zine is fine. Escaping probe: <script>alert('lw-issue')</script>",
                role_text: "author",
                role_dot: "dot-upload",
                labels: vec![],
                sha: "",
                link_title: "",
                link_href: "",
                attachments: vec![
                    Attachment {
                        name: "bad-order-10pp.pdf",
                        size: "1.2 MiB",
                        note: "original github.com/user-attachments/files/…",
                        replicas: "",
                    },
                    Attachment {
                        name: "expected.png",
                        size: "84 KiB",
                        note: "original github.com/user-attachments/assets/…",
                        replicas: "",
                    },
                ],
            },
            IssueEvent {
                kind: "label",
                actor: "mrk-dev",
                initial: "M",
                when: "2026-09-21 18:02",
                body: "",
                role_text: "",
                role_dot: "",
                labels: vec![label("bug", "dot-git"), label("pdf", "dot-ia")],
                sha: "",
                link_title: "",
                link_href: "",
                attachments: vec![],
            },
            IssueEvent {
                kind: "comment",
                actor: "mrk-dev",
                initial: "M",
                when: "2026-09-22 08:40",
                body: "Reproduced. The padding step runs after the signature split, so the leftover pages become their own half-sheet and sort to the front. It needs to happen before the split.",
                role_text: "maintainer",
                role_dot: "dot-ink",
                labels: vec![],
                sha: "",
                link_title: "",
                link_href: "",
                attachments: vec![],
            },
            IssueEvent {
                kind: "assignee",
                actor: "mrk-dev",
                initial: "M",
                when: "2026-09-22 08:41",
                body: "",
                role_text: "",
                role_dot: "",
                labels: vec![],
                sha: "",
                link_title: "",
                link_href: "",
                attachments: vec![],
            },
            IssueEvent {
                kind: "comment",
                actor: "jlin",
                initial: "J",
                when: "2026-09-25 19:03",
                body: "I can take a stab at this. Moving the pad call above split_signatures() and adding a test for 10 and 14 pages.",
                role_text: "",
                role_dot: "",
                labels: vec![],
                sha: "",
                link_title: "",
                link_href: "",
                attachments: vec![],
            },
            IssueEvent {
                kind: "pr",
                actor: "jlin",
                initial: "J",
                when: "2026-09-29 20:15",
                body: "",
                role_text: "",
                role_dot: "",
                labels: vec![],
                sha: "",
                link_title: "#47 Pad to a multiple of four before imposing",
                link_href: "#",
                attachments: vec![],
            },
            IssueEvent {
                kind: "comment",
                actor: "tomasz-r",
                initial: "T",
                when: "2026-10-01 07:52",
                body: "Tried the branch from #47 on my zines. The order is right now, including the 10 page one. Output attached.",
                role_text: "author",
                role_dot: "dot-upload",
                labels: vec![],
                sha: "",
                link_title: "",
                link_href: "",
                attachments: vec![Attachment {
                    name: "fixed-order-10pp.pdf",
                    size: "1.2 MiB",
                    note: "original github.com/user-attachments/files/…",
                    replicas: "",
                }],
            },
            IssueEvent {
                kind: "merge",
                actor: "mrk-dev",
                initial: "M",
                when: "2026-10-02 11:20",
                body: "Pad to a multiple of four before imposing (#47)",
                role_text: "",
                role_dot: "",
                labels: vec![],
                sha: "7be03d1",
                link_title: "",
                link_href: "",
                attachments: vec![],
            },
            IssueEvent {
                kind: "close",
                actor: "mrk-dev",
                initial: "M",
                when: "2026-10-02 11:20",
                body: "",
                role_text: "",
                role_dot: "",
                labels: vec![],
                sha: "7be03d1",
                link_title: "",
                link_href: "",
                attachments: vec![],
            },
            IssueEvent {
                kind: "comment",
                actor: "mrk-dev",
                initial: "M",
                when: "2026-11-27 16:05",
                body: "Shipped in 0.6.1.",
                role_text: "maintainer",
                role_dot: "dot-ink",
                labels: vec![],
                sha: "",
                link_title: "",
                link_href: "",
                attachments: vec![],
            },
        ],
    }
}

fn pull_request() -> Pull {
    Pull {
        source: "github",
        owner: "mrk-dev",
        repo: "zinepress",
        number: 77,
        title: "Add JPEG 2000 support",
        state_kind: "ok",
        state_label: "merged",
        author: "ines",
        opened: "2025-02-11",
        merged: "2025-03-02",
        branch: "main",
        snapshot_date: "2026-11-28",
        base_sha: "9e02c14",
        head_sha: "4c1a9f2",
        events: vec![
            PrEvent {
                kind: "comment",
                actor: "ines",
                initial: "I",
                when: "opened this pull request · 2025-02-11",
                body: "This adds a JP2 reader so scans from the new flatbed can stay lossless. The decoder is vendored because the license on the upstream library was unclear — see the note in vendor/README.",
                status_kind: "",
                status_label: "",
                attach_name: "",
                attach_size: "",
            },
            PrEvent {
                kind: "note",
                actor: "ines",
                initial: "I",
                when: "",
                body: "added 3 commits and changed the title from “jp2 reader” to “Add JPEG 2000 support”",
                status_kind: "",
                status_label: "",
                attach_name: "",
                attach_size: "",
            },
            PrEvent {
                kind: "review",
                actor: "jonas",
                initial: "J",
                when: "reviewed · 2025-02-19",
                body: "Two things: the decoder swallows errors when the codestream is truncated, and the license question needs an answer before merge. Everything else looks right.",
                status_kind: "warn",
                status_label: "changes requested",
                attach_name: "truncated-codestream.jp2",
                attach_size: "1.2 MiB · attachment · stored locally",
            },
            PrEvent {
                kind: "merge",
                actor: "jonas",
                initial: "J",
                when: "merged commit 4c1a9f2 into main · 2025-03-02",
                body: "",
                status_kind: "",
                status_label: "",
                attach_name: "",
                attach_size: "",
            },
        ],
        checks: vec![
            Check {
                name: "build (linux, gcc 2.7.2)",
                kind: "ok",
                label: "passed",
                log: "archived log",
                log_href: "#",
            },
            Check {
                name: "tests (40 dpi fixtures)",
                kind: "ok",
                label: "passed",
                log: "archived log",
                log_href: "#",
            },
            Check {
                name: "tests (300 dpi fixtures)",
                kind: "warn",
                label: "skipped",
                log: "asset not present in CI",
                log_href: "",
            },
        ],
        files: vec![
            ChangedFile {
                path: "src/jp2/decoder.c",
                add: 412,
                del: 0,
            },
            ChangedFile {
                path: "src/jp2/jp2.h",
                add: 58,
                del: 0,
            },
            ChangedFile {
                path: "src/image.c",
                add: 22,
                del: 7,
            },
            ChangedFile {
                path: "vendor/README",
                add: 31,
                del: 0,
            },
            ChangedFile {
                path: "tests/jp2_test.c",
                add: 96,
                del: 0,
            },
        ],
        labels: vec![
            label("enhancement", "dot-crawl"),
            label("licensing", "dot-ia"),
            label("needs test asset", "dot-git"),
        ],
        people: vec![
            Person {
                role: "author",
                name: "ines",
            },
            Person {
                role: "reviewer",
                name: "jonas",
            },
            Person {
                role: "assignee",
                name: "ines",
            },
            Person {
                role: "milestone",
                name: "1.4",
            },
        ],
        refs: vec![
            PullRef {
                number: "#71",
                text: "decoder conformance",
            },
            PullRef {
                number: "#80",
                text: "vendor license audit",
            },
        ],
    }
}

fn releases() -> Releases {
    Releases {
        owner: "mrk-dev",
        repo: "zinepress",
        items: vec![
            Release {
                tag: "v1.4.0",
                show_sha: true,
                state_kind: "ok",
                state_label: "latest at snapshot",
                body: "JPEG 2000 import, a rewritten colour pipeline, and the first build that runs on the new flatbed driver. Notes rendered from the release body at capture time.",
                footer: "Release tag v1.4.0 · commit 4c1a9f2 · published 2025-03-04 · captured 2026-11-28",
                assets: vec![
                    Asset {
                        name: "zinepress-1.4.0.tar.gz",
                        size: "4.1 MiB",
                        sha: "9c02a1…7de7",
                        origin_kind: "git",
                        origin_tip: "mirrored from a git remote",
                        state_kind: "ok",
                        state_label: "present",
                        downloadable: true,
                        torrent_hash: "",
                    },
                    Asset {
                        name: "zinepress-1.4.0-win32.zip",
                        size: "5.8 MiB",
                        sha: "41fe88…20c1",
                        origin_kind: "torrent",
                        origin_tip: "retrieved from a torrent swarm or web seed",
                        state_kind: "ok",
                        state_label: "present",
                        downloadable: true,
                        torrent_hash: "e7712a0c3b4d5e6f7a8b9c0d1e2f3a4b5c6d41fe",
                    },
                    Asset {
                        name: "zinepress-1.4.0-src.tar.gz",
                        size: "3.9 MiB",
                        sha: "—",
                        origin_kind: "",
                        origin_tip: "",
                        state_kind: "warn",
                        state_label: "not archived",
                        downloadable: false,
                        torrent_hash: "",
                    },
                ],
            },
            Release {
                tag: "v1.3.2",
                show_sha: false,
                state_kind: "",
                state_label: "",
                body: "Fixes the 16-bit TIFF crash. Maintenance release.",
                footer: "Captured 2026-11-28 · notes and assets complete.",
                assets: vec![Asset {
                    name: "zinepress-1.3.2.tar.gz",
                    size: "3.7 MiB",
                    sha: "—",
                    origin_kind: "",
                    origin_tip: "",
                    state_kind: "ok",
                    state_label: "present",
                    downloadable: true,
                    torrent_hash: "",
                }],
            },
        ],
    }
}

fn wiki() -> Wiki {
    Wiki {
        owner: "mrk-dev",
        repo: "zinepress",
        title: "Installation",
        lead: "wiki · every page is a git repository of its own; full history is mirrored, not just the current text.",
        body_title: "Building from source",
        body_lead: "Zinepress needs a C compiler, libtiff and, for JPEG 2000 support, the vendored openjpeg tree. The build is a plain Makefile; there is no autotools step.",
        code: "$ ./configure --with-jp2\n$ make -j4\n$ make check\n$ sudo make install",
        note: "The 300 dpi test fixtures are not in the repository. They ship as a torrent; see tests/README for the magnet link. Placing them in tests/assets/ before make check avoids the skipped tests.",
        last_edit: "2025-04-18 by jonas",
        captured: "2026-11-28 02:14 UTC",
        snapshot: "2026-11-28 02:14 UTC",
        page_count: 12,
        pages: vec![
            WikiNav {
                name: "Installation",
                current: true,
            },
            WikiNav {
                name: "Scanning workflow",
                current: false,
            },
            WikiNav {
                name: "Colour management",
                current: false,
            },
            WikiNav {
                name: "Troubleshooting",
                current: false,
            },
            WikiNav {
                name: "Licensing FAQ",
                current: false,
            },
            WikiNav {
                name: "Contributor guide",
                current: false,
            },
        ],
        history: vec![
            WikiCommit {
                sha: "b71c0e4",
                message: "note the JP2 fixture torrent",
                author: "jonas",
                date: "2025-04-18",
            },
            WikiCommit {
                sha: "2af9910",
                message: "fix configure flag",
                author: "ines",
                date: "2025-03-30",
            },
            WikiCommit {
                sha: "8c4d117",
                message: "initial import from the old wiki",
                author: "jonas",
                date: "2025-03-21",
            },
        ],
    }
}

fn torrent_index() -> TorrentIndex {
    TorrentIndex {
        stats: vec![
            Stat {
                label: "indexed",
                figure: "18,402",
                delta: "+211 this week",
            },
            Stat {
                label: "payload held",
                figure: "1.9 TiB",
                delta: "41 torrents with files",
            },
            Stat {
                label: "metadata only",
                figure: "18,361",
                delta: "99.8% of the index",
            },
            Stat {
                label: "DHT discoveries",
                figure: "96,288",
                delta: "24 h, 20k/h cap",
            },
        ],
        facets: vec![
            Facet {
                name: "source",
                items: vec![
                    FacetItem {
                        name: "All",
                        count: "18,402",
                        on: true,
                    },
                    FacetItem {
                        name: "Internet Archive",
                        count: "17,906",
                        on: false,
                    },
                    FacetItem {
                        name: "DHT",
                        count: "412",
                        on: false,
                    },
                    FacetItem {
                        name: "Uploaded",
                        count: "84",
                        on: false,
                    },
                ],
            },
            Facet {
                name: "state",
                items: vec![
                    FacetItem {
                        name: "Indexed",
                        count: "18,361",
                        on: false,
                    },
                    FacetItem {
                        name: "Fetching",
                        count: "7",
                        on: false,
                    },
                    FacetItem {
                        name: "Partial",
                        count: "22",
                        on: false,
                    },
                    FacetItem {
                        name: "Complete",
                        count: "12",
                        on: false,
                    },
                    FacetItem {
                        name: "Blocked",
                        count: "0",
                        on: false,
                    },
                ],
            },
            Facet {
                name: "content",
                items: vec![
                    FacetItem {
                        name: "Software",
                        count: "6,210",
                        on: false,
                    },
                    FacetItem {
                        name: "Audio",
                        count: "4,882",
                        on: false,
                    },
                    FacetItem {
                        name: "Video",
                        count: "3,117",
                        on: false,
                    },
                    FacetItem {
                        name: "Text",
                        count: "2,904",
                        on: false,
                    },
                    FacetItem {
                        name: "Images",
                        count: "1,289",
                        on: false,
                    },
                ],
            },
        ],
        rows: vec![
            TorrentRow {
                hash: "1a4f000000000000000000000000000000009c02",
                name: "gratefuldead1977-05-08",
                short: "1a4f…9c02",
                origin_kind: "ia-item",
                origin_tip: "downloaded from an Internet Archive item",
                size: "2.1 GiB",
                files: 14,
                pct: 100,
                availability: "complete",
                state_kind: "ok",
                state_label: "complete",
            },
            TorrentRow {
                hash: "e7712a0c3b4d5e6f7a8b9c0d1e2f3a4b5c6d41fe",
                name: "nightowl-bbs-1997.iso",
                short: "e771…41fe",
                origin_kind: "torrent",
                origin_tip: "retrieved from a torrent swarm or web seed",
                size: "688 MiB",
                files: 1,
                pct: 87,
                availability: "87%",
                state_kind: "warn",
                state_label: "partial",
            },
            TorrentRow {
                hash: "0b93000000000000000000000000000000007de7",
                name: "zinepress-1.4.0-win32.zip",
                short: "0b93…7de7",
                origin_kind: "upload",
                origin_tip: "uploaded directly",
                size: "5.8 MiB",
                files: 1,
                pct: 100,
                availability: "complete",
                state_kind: "ok",
                state_label: "complete",
            },
            TorrentRow {
                hash: "77aa00000000000000000000000000000000c49a",
                name: "static-bloom-issues-1-12",
                short: "77aa…c49a",
                origin_kind: "torrent",
                origin_tip: "retrieved from a torrent swarm or web seed",
                size: "4.2 GiB",
                files: 12,
                pct: 12,
                availability: "12%",
                state_kind: "none",
                state_label: "metadata only",
            },
            TorrentRow {
                hash: "cc12000000000000000000000000000000001de7",
                name: "petals-of-insanity-src",
                short: "cc12…1de7",
                origin_kind: "torrent",
                origin_tip: "retrieved from a torrent swarm or web seed",
                size: "18.4 MiB",
                files: 1,
                pct: 0,
                availability: "not held",
                state_kind: "none",
                state_label: "metadata only",
            },
        ],
        discoveries: vec![
            Discovery {
                time: "14:02",
                name: "night-owl-ansi-pack-1996.zip",
                size: "221 MiB",
                files: 1,
                kind: "ok",
                label: "accepted",
            },
            Discovery {
                time: "13:58",
                name: "sysop-newsletter-archive",
                size: "1.8 GiB",
                files: 212,
                kind: "ok",
                label: "accepted",
            },
            Discovery {
                time: "13:55",
                name: "unnamed-9f2c",
                size: "4.1 GiB",
                files: 1,
                kind: "warn",
                label: "blocked by extension",
            },
            Discovery {
                time: "13:51",
                name: "zine-scans-1994-1999",
                size: "12.7 GiB",
                files: 48,
                kind: "ok",
                label: "accepted",
            },
        ],
    }
}

fn torrent_details() -> Vec<TorrentDetail> {
    vec![
        TorrentDetail {
            hash: "e7712a0c3b4d5e6f7a8b9c0d1e2f3a4b5c6d41fe",
            short: "e7712a0c…41fe",
            name: "nightowl-bbs-1997.iso",
            size: "688 MiB",
            file_count: 1,
            discovered: "2026-11-28 via DHT",
            availability: "87%",
            availability_pct: 87,
            partial: true,
            files: vec![TFile {
                idx: "01",
                name: "nightowl-bbs-1997.iso",
                kind: "ISO 9660 · 688 MiB · piece length 256 KiB",
                size: "688 MiB",
                state_kind: "warn",
                state_label: "87% · 214 pieces missing",
                partial: true,
            }],
            pieces: pieces(2112, 1842, 3),
            held_pieces: "1,842",
            total_pieces: "2,112",
            failed_pieces: 3,
            piece_length: "256 KiB",
            dedupe: vec![
                Dedupe {
                    path: "/docs/NIGHT-OWL.TXT",
                    origin_kind: "ia-item",
                    origin_tip: "downloaded from an Internet Archive item",
                },
                Dedupe {
                    path: "/docs/SYSOP.TXT",
                    origin_kind: "ia-item",
                    origin_tip: "downloaded from an Internet Archive item",
                },
                Dedupe {
                    path: "/ansi/LOGIN.ANS",
                    origin_kind: "ia-item",
                    origin_tip: "downloaded from an Internet Archive item",
                },
            ],
            dedupe_count: 12,
            dedupe_saved: "96 MiB",
            fetch_bytes: "592 MiB",
            trackers: vec![
                "udp://tracker.opentrackr.org:1337",
                "udp://open.demonii.com:1337",
            ],
            webseed: "ws://archive.local/torrents/e7712a0c…41fe",
            peers: vec![
                Peer {
                    addr: "51.9.4.2:51413",
                    client: "Transmission 4.0",
                    down: "688 MiB",
                    left: "0",
                },
                Peer {
                    addr: "87.2.11.9:6881",
                    client: "qBittorrent 4.6",
                    down: "412 MiB",
                    left: "276 MiB",
                },
            ],
            hash_v2: "—",
            created_by: "ok@nightowl.example",
            private: "no",
            fetch_allowed: true,
            seed_allowed: true,
        },
        TorrentDetail {
            hash: "1a4f000000000000000000000000000000009c02",
            short: "1a4f…9c02",
            name: "gratefuldead1977-05-08",
            size: "2.1 GiB",
            file_count: 14,
            discovered: "2026-09-02 via Internet Archive item",
            availability: "100%",
            availability_pct: 100,
            partial: false,
            files: vec![TFile {
                idx: "01",
                name: "gratefuldead1977-05-08.flac16",
                kind: "Directory · 14 files · piece length 1 MiB",
                size: "2.1 GiB",
                state_kind: "ok",
                state_label: "complete",
                partial: false,
            }],
            pieces: pieces(512, 512, 0),
            held_pieces: "512",
            total_pieces: "512",
            failed_pieces: 0,
            piece_length: "1 MiB",
            dedupe: vec![],
            dedupe_count: 0,
            dedupe_saved: "0 B",
            fetch_bytes: "0 B",
            trackers: vec!["udp://tracker.opentrackr.org:1337"],
            webseed: "ws://archive.local/torrents/1a4f…9c02",
            peers: vec![],
            hash_v2: "—",
            created_by: "IA",
            private: "no",
            fetch_allowed: false,
            seed_allowed: true,
        },
        TorrentDetail {
            hash: "0b93000000000000000000000000000000007de7",
            short: "0b93…7de7",
            name: "zinepress-1.4.0-win32.zip",
            size: "5.8 MiB",
            file_count: 1,
            discovered: "2026-11-28 via upload",
            availability: "100%",
            availability_pct: 100,
            partial: false,
            files: vec![TFile {
                idx: "01",
                name: "zinepress-1.4.0-win32.zip",
                kind: "ZIP archive · 5.8 MiB · piece length 64 KiB",
                size: "5.8 MiB",
                state_kind: "ok",
                state_label: "complete",
                partial: false,
            }],
            pieces: pieces(93, 93, 0),
            held_pieces: "93",
            total_pieces: "93",
            failed_pieces: 0,
            piece_length: "64 KiB",
            dedupe: vec![],
            dedupe_count: 0,
            dedupe_saved: "0 B",
            fetch_bytes: "0 B",
            trackers: vec!["udp://tracker.opentrackr.org:1337"],
            webseed: "ws://archive.local/torrents/0b93…7de7",
            peers: vec![],
            hash_v2: "—",
            created_by: "mara",
            private: "no",
            fetch_allowed: false,
            seed_allowed: true,
        },
        TorrentDetail {
            hash: "77aa00000000000000000000000000000000c49a",
            short: "77aa…c49a",
            name: "static-bloom-issues-1-12",
            size: "4.2 GiB",
            file_count: 12,
            discovered: "2026-11-19 via DHT",
            availability: "12%",
            availability_pct: 12,
            partial: false,
            files: vec![TFile {
                idx: "01",
                name: "static-bloom-issues-1-12",
                kind: "Directory · 12 files · piece length 512 KiB",
                size: "4.2 GiB",
                state_kind: "none",
                state_label: "not archived",
                partial: false,
            }],
            pieces: pieces(1024, 122, 0),
            held_pieces: "122",
            total_pieces: "1,024",
            failed_pieces: 0,
            piece_length: "512 KiB",
            dedupe: vec![],
            dedupe_count: 0,
            dedupe_saved: "0 B",
            fetch_bytes: "4.2 GiB",
            trackers: vec!["udp://open.demonii.com:1337"],
            webseed: "ws://archive.local/torrents/77aa…c49a",
            peers: vec![],
            hash_v2: "—",
            created_by: "unknown",
            private: "no",
            fetch_allowed: true,
            seed_allowed: false,
        },
        TorrentDetail {
            hash: "cc12000000000000000000000000000000001de7",
            short: "cc12…1de7",
            name: "petals-of-insanity-src",
            size: "18.4 MiB",
            file_count: 1,
            discovered: "2026-10-30 via DHT",
            availability: "0%",
            availability_pct: 0,
            partial: false,
            files: vec![TFile {
                idx: "01",
                name: "petals-of-insanity-src.tar.gz",
                kind: "gzip archive · 18.4 MiB · piece length 64 KiB",
                size: "18.4 MiB",
                state_kind: "none",
                state_label: "not archived",
                partial: false,
            }],
            pieces: pieces(294, 0, 0),
            held_pieces: "0",
            total_pieces: "294",
            failed_pieces: 0,
            piece_length: "64 KiB",
            dedupe: vec![],
            dedupe_count: 0,
            dedupe_saved: "0 B",
            fetch_bytes: "18.4 MiB",
            trackers: vec!["udp://tracker.opentrackr.org:1337"],
            webseed: "",
            peers: vec![],
            hash_v2: "—",
            created_by: "unknown",
            private: "no",
            fetch_allowed: true,
            seed_allowed: false,
        },
    ]
}

fn export() -> Export {
    Export {
        scopes: vec![
            "Collection: small-web (1,204 items, 84.2 GiB)",
            "Whole archive (7,300 items, 512 GiB)",
            "Item: gratefuldead1977-05-08",
            "Git repository: mrk-dev/zinepress",
            "Web captures: example.org (1996–2001)",
        ],
        formats: vec![
            EFormat {
                name: "BagIt 1.0",
                hint: "Files plus manifest-sha256, bag-info with source organisation and external identifier. The safe default for handing data to another institution.",
                checked: true,
            },
            EFormat {
                name: "WARC + index",
                hint: "Synthesised WARC for web captures, plus a CDX file. Payload comes from the original stored records, offsets preserved.",
                checked: false,
            },
            EFormat {
                name: "JSONL metadata",
                hint: "Metadata, provenance and file references only. No payload; useful for catalogues and re-ingest elsewhere.",
                checked: false,
            },
            EFormat {
                name: "Torrent",
                hint: "Content-addressed pieces plus a generated .torrent and magnet with our web seed. For bulk transfer to peers.",
                checked: false,
            },
        ],
        manifest: "bagit.txt\nbag-info.txt\nmanifest-sha256.txt        1,204 lines\ndata/items/01JD4ZQ8M2/…    84.2 GiB\ndata/manifests/provenance.jsonl  1,204 lines\ndata/manifests/origins.txt       IA 803 · crawl 284 · upload 117",
        estimates: vec![
            Kv {
                key: "estimated size",
                value: "84.4 GiB",
            },
            Kv {
                key: "estimated time",
                value: "~2 h from nas-warm",
            },
            Kv {
                key: "checksums",
                value: "sha256 per file, blake3 in provenance",
            },
            Kv {
                key: "origin labels",
                value: "included in bag-info and per item",
            },
        ],
        recent: vec![
            ExportRun {
                name: "small-web-bagit-2026-11-30",
                meta: "84.4 GiB · verified",
                kind: "ok",
                label: "verified",
            },
            ExportRun {
                name: "zinepress-1.4.0-bundle",
                meta: "4.1 MiB · verified",
                kind: "ok",
                label: "verified",
            },
            ExportRun {
                name: "example.org-warc-2026-11-24",
                meta: "1.2 GiB · verified",
                kind: "ok",
                label: "verified",
            },
            ExportRun {
                name: "local-history-jsonl",
                meta: "18 MiB · expired",
                kind: "none",
                label: "removed",
            },
        ],
    }
}

fn ingest() -> Ingest {
    Ingest {
        ia_rows: vec![
            IaRow {
                item: "gratefuldead1977-05-08",
                files: "14 of 22",
                bytes: "2.1 GiB",
                torrent: "found",
                verify_kind: "ok",
                verify_label: "will verify",
            },
            IaRow {
                item: "nightowl-bbs-1997",
                files: "1 of 1",
                bytes: "688 MiB",
                torrent: "found",
                verify_kind: "ok",
                verify_label: "will verify",
            },
            IaRow {
                item: "cdx: example.org/docs/*",
                files: "3 captures",
                bytes: "184 KiB",
                torrent: "n/a",
                verify_kind: "none",
                verify_label: "no digest",
            },
        ],
        torrent_rows: vec![
            IngestTorrentRow {
                short: "e771…41fe",
                name: "nightowl-bbs-1997.iso",
                size: "688 MiB",
                have: "12 files (96 MiB)",
                action_kind: "ok",
                action_label: "fetch 592 MiB",
            },
            IngestTorrentRow {
                short: "77aa…c49a",
                name: "static-bloom-issues-1-12",
                size: "4.2 GiB",
                have: "0",
                action_kind: "none",
                action_label: "metadata only",
            },
        ],
        folder_rows: vec![
            FolderRow {
                kind: "ok",
                label: "new",
                files: 412,
                bytes: "18.4 GiB",
            },
            FolderRow {
                kind: "none",
                label: "duplicate content",
                files: 88,
                bytes: "3.1 GiB",
            },
            FolderRow {
                kind: "warn",
                label: "larger than limit",
                files: 3,
                bytes: "44 GiB",
            },
            FolderRow {
                kind: "bad",
                label: "unreadable",
                files: 1,
                bytes: "—",
            },
        ],
    }
}

fn upload() -> Upload {
    Upload {
        file_count: 5,
        total_size: "612 MiB",
        file_meta: "PDF · 48 pages · 212 MiB",
        title: "Static Bloom no. 7, spring 1996",
        description: "Photocopied zine, 48 pages, spring 1996. Scanned at 600 dpi from the editor's own copy. Escaping probe: <script>alert('lw-upload')</script>",
        tags: vec![
            Tag {
                ns: "year:",
                value: "1996",
            },
            Tag {
                ns: "medium:",
                value: "zine",
            },
            Tag {
                ns: "lang:",
                value: "en",
            },
            Tag {
                ns: "",
                value: "photocopy",
            },
        ],
        footer: "4 files will be stored, 1 skipped. 188 MiB saved by deduplication.",
        stored_count: 4,
        skipped: 1,
        saved: "188 MiB",
        files: vec![
            UploadFile {
                name: "static-bloom-07.pdf",
                meta: "PDF · 48 pages · 212 MiB",
                thumb: "th-zine",
                fallback_icon: false,
                kind: "uploading",
                status_kind: "run",
                status_label: "uploading 63%",
                pct: 63,
                blake3: "",
                duplicate_title: "",
                duplicate_meta: "",
                similar_note: "",
                similar_size: "",
                wait_note: "",
            },
            UploadFile {
                name: "static-bloom-07-cover.tif",
                meta: "TIFF · 600 dpi · 96 MiB",
                thumb: "th-photo",
                fallback_icon: false,
                kind: "new",
                status_kind: "ok",
                status_label: "new, will be stored",
                pct: 0,
                blake3: "blake3 4be1…92d0",
                duplicate_title: "",
                duplicate_meta: "",
                similar_note: "",
                similar_size: "",
                wait_note: "",
            },
            UploadFile {
                name: "static-bloom-05.pdf",
                meta: "PDF · 40 pages · 188 MiB",
                thumb: "th-zine",
                fallback_icon: false,
                kind: "duplicate",
                status_kind: "warn",
                status_label: "duplicate, 0 B stored",
                pct: 0,
                blake3: "e9a1…c07b",
                duplicate_title: "Static Bloom no. 5, autumn 1995",
                duplicate_meta: "upload · mara, 2026-09-02 · Zines and small press · 188 MiB · 3 of 3 replicas",
                similar_note: "",
                similar_size: "",
                wait_note: "",
            },
            UploadFile {
                name: "ithaca-times-1977-05-06-rescan.pdf",
                meta: "PDF · 24 pages · 112 MiB",
                thumb: "th-doc",
                fallback_icon: false,
                kind: "similar",
                status_kind: "warn",
                status_label: "similar item",
                pct: 0,
                blake3: "",
                duplicate_title: "",
                duplicate_meta: "",
                similar_note: "Different bytes, but the same title and nearly the same size as ",
                similar_size: "(88 MiB). It will be filed as a version of that item.",
                wait_note: "",
            },
            UploadFile {
                name: "static-bloom-07-notes.txt",
                meta: "Text · 4 KiB",
                thumb: "",
                fallback_icon: true,
                kind: "waiting",
                status_kind: "none",
                status_label: "waiting",
                pct: 0,
                blake3: "",
                duplicate_title: "",
                duplicate_meta: "",
                similar_note: "",
                similar_size: "",
                wait_note: "Waiting for a free upload slot",
            },
        ],
    }
}
