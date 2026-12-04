//! Reader fixtures. Static mock data mirroring `mockups/`; no I/O, no DB.
//!
//! Replace with repository calls at merge. Template field names stay the same.

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct Stats {
    pub items: &'static str,
    pub captures: &'static str,
    pub repos: &'static str,
    pub tiers: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub id: &'static str,
    pub title: &'static str,
    pub original_url: &'static str,
    pub original_label: &'static str,
    pub origin_kind: &'static str,
    pub origin_label: &'static str,
    pub media_kind: &'static str,
    pub size: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct Collection {
    pub slug: &'static str,
    pub title: &'static str,
    pub lede: &'static str,
    pub count: &'static str,
    pub bytes: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct Tag {
    pub name: &'static str,
    pub namespace: &'static str,
    pub count: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct Capture {
    pub url: &'static str,
    pub title: &'static str,
    pub timestamp: &'static str,
    pub captured_by: &'static str,
}

const STATS: Stats = Stats {
    items: "48,213",
    captures: "1.92 million",
    repos: "64",
    tiers: "three",
};

static ITEMS: &[Item] = &[
    Item {
        id: "ia-gd1977-05-08",
        title: "Grateful Dead live at Barton Hall, Cornell University, 1977-05-08",
        original_url: "https://archive.org/details/gratefuldead1977-05-08",
        original_label: "archive.org/details/gratefuldead1977-05-08",
        origin_kind: "ia-item",
        origin_label: "IA · item",
        media_kind: "audio",
        size: "1.38 GiB",
    },
    Item {
        id: "up-static-bloom-7",
        title: "Static Bloom no. 7, spring 1996",
        original_url: "",
        original_label: "",
        origin_kind: "upload",
        origin_label: "upload",
        media_kind: "zine",
        size: "212 MiB",
    },
    Item {
        id: "warc-deadlists-2004",
        title: "deadlists-2004.warc.gz",
        original_url: "https://example.org/warc/deadlists-2004.warc.gz",
        original_label: "example.org/warc/deadlists-2004.warc.gz",
        origin_kind: "warc",
        origin_label: "WARC",
        media_kind: "warc",
        size: "892 MiB",
    },
];

static COLLECTIONS: &[Collection] = &[
    Collection {
        slug: "dead-tapes",
        title: "Grateful Dead tapes",
        lede: "Soundboard and audience recordings, mostly from the Internet Archive's Live Music Archive. Every file keeps its upstream digest beside the local one.",
        count: "1,204",
        bytes: "1.9 TiB",
    },
    Collection {
        slug: "small-web",
        title: "Small web",
        lede: "Dial-up boards, gopher holes and finger plans: the pre-web internet, with the sysop newsletters that documented it.",
        count: "12,884",
        bytes: "402 GiB",
    },
    Collection {
        slug: "zines",
        title: "Zines and small press",
        lede: "Uploaded scans of zines, quarterlies and one-shot pamphlets, with OCR text where the uploader supplied it.",
        count: "318",
        bytes: "84 GiB",
    },
];

static TAGS: &[Tag] = &[
    Tag {
        name: "year:1998",
        namespace: "year",
        count: "1,392",
    },
    Tag {
        name: "year:1977",
        namespace: "year",
        count: "214",
    },
    Tag {
        name: "medium:zine",
        namespace: "medium",
        count: "318",
    },
    Tag {
        name: "source:ia",
        namespace: "source",
        count: "24,806",
    },
];

static CAPTURE: Capture = Capture {
    url: "http://www.geocities.com/SiliconValley/Lakes/3318/",
    title: "Pixel Pete's Homepage",
    timestamp: "1998-06-14T09:21:44Z",
    captured_by: "Internet Archive",
};

static TIMEMAP_TARGET: &str = "http://www.geocities.com/SiliconValley/Lakes/3318/";

pub fn stats() -> &'static Stats {
    &STATS
}

pub fn item(id: &str) -> Option<&'static Item> {
    ITEMS.iter().find(|i| i.id == id)
}

pub fn items() -> &'static [Item] {
    ITEMS
}

pub fn collection(slug: &str) -> Option<&'static Collection> {
    COLLECTIONS.iter().find(|c| c.slug == slug)
}

pub fn collections() -> &'static [Collection] {
    COLLECTIONS
}

pub fn tag(name: &str) -> Option<&'static Tag> {
    TAGS.iter().find(|t| t.name == name)
}

pub fn capture() -> &'static Capture {
    &CAPTURE
}

pub fn timemap_target() -> &'static str {
    TIMEMAP_TARGET
}

pub fn search_total() -> &'static str {
    "1,771"
}

pub fn search_elapsed() -> &'static str {
    "0.04"
}
