//! Shared field limits and validation messages for the API and HTML UI.

pub const MAX_TITLE_CHARS: usize = 1024;
pub const MAX_DESCRIPTION_CHARS: usize = 65_536;
pub const MAX_COLLECTION_NAME_CHARS: usize = 256;
pub const MAX_TAGS_PER_REQUEST: usize = 32;

pub fn validate_title(title: &str) -> Result<(), &'static str> {
    if title.trim().is_empty() || title.chars().count() > MAX_TITLE_CHARS {
        Err("title must be 1..=1024 characters")
    } else {
        Ok(())
    }
}

pub fn validate_description(description: &str) -> Result<(), &'static str> {
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        Err("description is too long")
    } else {
        Ok(())
    }
}

pub fn validate_collection_name(name: &str) -> Result<(), &'static str> {
    if name.trim().is_empty() || name.chars().count() > MAX_COLLECTION_NAME_CHARS {
        Err("name must be 1..=256 characters")
    } else {
        Ok(())
    }
}

pub fn validate_tag_count(count: usize) -> Result<(), &'static str> {
    if count > MAX_TAGS_PER_REQUEST {
        Err("at most 32 tags per request")
    } else {
        Ok(())
    }
}
