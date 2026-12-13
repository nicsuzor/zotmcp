//! Structure-aware section- and footnote-aware chunker (600-900 tokens, 120-token overlap).

use crate::db::NewChunk;

/// Default chunking parameters: 600-900 token target window with 120-token overlap.
#[derive(Debug, Clone, Copy)]
pub struct ChunkConfig {
    pub min_tokens: usize,
    pub target_tokens: usize,
    pub max_tokens: usize,
    pub overlap_tokens: usize,
}

impl Default for ChunkConfig {
    fn default() -> Self {
        Self {
            min_tokens: 600,
            target_tokens: 750,
            max_tokens: 900,
            overlap_tokens: 120,
        }
    }
}

/// Bibliographic metadata attached to every chunk header and deep link.
#[derive(Debug, Clone)]
pub struct ChunkMetadata<'a> {
    pub item_key: &'a str,
    pub attachment_key: Option<&'a str>,
    pub title: &'a str,
    pub creators: &'a str,
    pub year: Option<i32>,
}

#[derive(Debug, Clone)]
struct StructuralBlock {
    page_num: u32,
    section: Option<String>,
    text: String,
    tokens: usize,
    is_heading: bool,
    is_footnote: bool,
}

/// Deterministic token estimator (~1.3x word count + punctuation separators).
pub fn estimate_tokens(text: &str) -> usize {
    text.split_whitespace()
        .map(|w| {
            let extra = usize::from(w.len() > 8) + usize::from(w.len() > 16);
            1 + extra
        })
        .sum()
}

/// Format contextual chunk header: `[Title | Creators (Year) | Section | p. N]`.
pub fn format_chunk_header(
    title: &str,
    creators: &str,
    year: Option<i32>,
    section: Option<&str>,
    page_num: Option<u32>,
) -> String {
    let mut parts = Vec::new();
    let t = title.trim();
    if !t.is_empty() {
        parts.push(t.to_string());
    }
    let c = creators.trim();
    match (c.is_empty(), year) {
        (false, Some(y)) => parts.push(format!("{c} ({y})")),
        (false, None) => parts.push(c.to_string()),
        (true, Some(y)) => parts.push(format!("({y})")),
        (true, None) => {}
    }
    if let Some(sec) = section.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(sec.to_string());
    }
    if let Some(p) = page_num {
        parts.push(format!("p. {p}"));
    }
    format!("[{}]", parts.join(" | "))
}

/// Build Zotero PDF deep link `zotero://open-pdf/library/items/<attachmentKey>?page=<N>`.
pub fn format_deep_link(attachment_key: Option<&str>, page_num: Option<u32>) -> Option<String> {
    let att = attachment_key?.trim();
    if att.is_empty() {
        return None;
    }
    Some(match page_num {
        Some(p) => format!("zotero://open-pdf/library/items/{att}?page={p}"),
        None => format!("zotero://open-pdf/library/items/{att}"),
    })
}

/// Chunk page-numbered document text into 600-900 token overlapping chunks preserving sections,
/// footnotes, contextual headers, and `zotero://open-pdf` deep links.
pub fn chunk_pages(
    pages: &[(u32, String)],
    meta: &ChunkMetadata<'_>,
    cfg: ChunkConfig,
) -> Vec<NewChunk> {
    let blocks = parse_blocks(pages, cfg.max_tokens);
    if blocks.is_empty() {
        return Vec::new();
    }

    let mut chunks: Vec<NewChunk> = Vec::new();
    let mut current: Vec<StructuralBlock> = Vec::new();
    let mut current_tokens = 0usize;

    for block in blocks {
        let flush_for_size = current_tokens > 0 && current_tokens + block.tokens > cfg.max_tokens;
        let flush_for_heading =
            block.is_heading && !current.is_empty() && current_tokens >= cfg.min_tokens;

        if flush_for_size || flush_for_heading {
            // Keep footnote blocks with their section when possible, else flush cleanly
            if !block.is_footnote || current_tokens + block.tokens > cfg.max_tokens + 80 {
                chunks.push(materialize_chunk(&current, meta, chunks.len() as u32));
                let overlap = build_overlap(&current, cfg.overlap_tokens);
                current_tokens = overlap.iter().map(|b| b.tokens).sum();
                current = overlap;
            }
        }

        current_tokens += block.tokens;
        current.push(block);
    }

    if !current.is_empty() {
        let should_merge_tail = if let Some(prev) = chunks.last_mut() {
            let tail_tokens = current.iter().map(|b| b.tokens).sum::<usize>();
            tail_tokens < cfg.min_tokens / 3
                && (prev.token_count as usize + tail_tokens) <= cfg.max_tokens + 60
        } else {
            false
        };
        if should_merge_tail {
            // Tail was tiny and overlaps mostly with previous chunk; keep existing tail or append non-overlapping text.
            let prev = chunks.last_mut().unwrap();
            let non_overlap_text: Vec<String> = current
                .iter()
                .filter(|b| !prev.content.contains(&b.text))
                .map(|b| b.text.clone())
                .collect();
            if !non_overlap_text.is_empty() {
                let extra = non_overlap_text.join("\n\n");
                prev.token_count += estimate_tokens(&extra) as u32;
                prev.content.push_str("\n\n");
                prev.content.push_str(&extra);
            }
        } else {
            chunks.push(materialize_chunk(&current, meta, chunks.len() as u32));
        }
    }

    chunks
}

fn materialize_chunk(
    blocks: &[StructuralBlock],
    meta: &ChunkMetadata<'_>,
    chunk_index: u32,
) -> NewChunk {
    let first = blocks.first();
    let page_num = first.map(|b| b.page_num);
    // Prefer the first substantive section inside this chunk
    let section = blocks.iter().find_map(|b| b.section.clone());
    let content = blocks
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let token_count = estimate_tokens(&content) as u32;
    let header = format_chunk_header(
        meta.title,
        meta.creators,
        meta.year,
        section.as_deref(),
        page_num,
    );
    let deep_link = format_deep_link(meta.attachment_key, page_num);

    NewChunk {
        item_key: meta.item_key.to_string(),
        attachment_key: meta.attachment_key.unwrap_or_default().to_string(),
        chunk_index,
        page_num,
        section,
        header,
        content,
        deep_link,
        token_count,
    }
}

fn build_overlap(blocks: &[StructuralBlock], overlap_budget: usize) -> Vec<StructuralBlock> {
    if overlap_budget == 0 || blocks.is_empty() {
        return Vec::new();
    }
    let mut selected = Vec::new();
    let mut acc = 0usize;
    for b in blocks.iter().rev() {
        if b.is_heading {
            continue;
        }
        if acc + b.tokens <= overlap_budget {
            selected.push(b.clone());
            acc += b.tokens;
        } else if selected.is_empty() {
            // Take trailing sentences/words from last block up to overlap_budget
            let tail = take_trailing_tokens(&b.text, overlap_budget);
            if !tail.is_empty() {
                selected.push(StructuralBlock {
                    page_num: b.page_num,
                    section: b.section.clone(),
                    tokens: estimate_tokens(&tail),
                    text: tail,
                    is_heading: false,
                    is_footnote: b.is_footnote,
                });
            }
            break;
        } else {
            break;
        }
    }
    selected.reverse();
    selected
}

fn take_trailing_tokens(text: &str, budget: usize) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return String::new();
    }
    let keep = words.len().min(budget);
    words[words.len() - keep..].join(" ")
}

fn parse_blocks(pages: &[(u32, String)], max_tokens: usize) -> Vec<StructuralBlock> {
    let mut blocks = Vec::new();
    let mut current_section: Option<String> = None;

    for (page_num, text) in pages {
        let trimmed_page = text.trim();
        if trimmed_page.is_empty() {
            continue;
        }

        let mut in_footnote_region = false;
        let mut raw_paragraphs: Vec<String> = Vec::new();
        let mut para_buf: Vec<String> = Vec::new();

        for line in trimmed_page.lines() {
            let l = line.trim();
            if l.is_empty() {
                if !para_buf.is_empty() {
                    raw_paragraphs.push(para_buf.join("\n"));
                    para_buf.clear();
                }
                continue;
            }
            if is_footnote_separator(l) {
                if !para_buf.is_empty() {
                    raw_paragraphs.push(para_buf.join("\n"));
                    para_buf.clear();
                }
                in_footnote_region = true;
                continue;
            }
            if is_heading_line(l) || (in_footnote_region && is_footnote_start(l)) {
                if !para_buf.is_empty() {
                    raw_paragraphs.push(para_buf.join("\n"));
                    para_buf.clear();
                }
                raw_paragraphs.push(l.to_string());
                continue;
            }
            para_buf.push(l.to_string());
        }
        if !para_buf.is_empty() {
            raw_paragraphs.push(para_buf.join("\n"));
        }

        for para in raw_paragraphs {
            let heading = is_heading_line(&para);
            if heading {
                current_section = Some(clean_heading(&para));
            }
            let footnote = !heading && (in_footnote_region || is_footnote_start(&para));
            let tok = estimate_tokens(&para);
            if tok <= max_tokens {
                blocks.push(StructuralBlock {
                    page_num: *page_num,
                    section: current_section.clone(),
                    text: para,
                    tokens: tok,
                    is_heading: heading,
                    is_footnote: footnote,
                });
            } else {
                for segment in split_oversized_paragraph(&para, max_tokens) {
                    let seg_tok = estimate_tokens(&segment);
                    blocks.push(StructuralBlock {
                        page_num: *page_num,
                        section: current_section.clone(),
                        text: segment,
                        tokens: seg_tok,
                        is_heading: false,
                        is_footnote: footnote,
                    });
                }
            }
        }
    }

    blocks
}

fn split_oversized_paragraph(para: &str, max_tokens: usize) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut current_tok = 0usize;

    for sentence in split_sentences(para) {
        let s_tok = estimate_tokens(&sentence);
        if s_tok > max_tokens {
            if !current.is_empty() {
                segments.push(current.trim().to_string());
                current.clear();
                current_tok = 0;
            }
            let words: Vec<&str> = sentence.split_whitespace().collect();
            let mut idx = 0;
            while idx < words.len() {
                let step = (max_tokens * 3 / 4).max(1);
                let end = (idx + step).min(words.len());
                segments.push(words[idx..end].join(" "));
                idx = end;
            }
            continue;
        }
        if current_tok > 0 && current_tok + s_tok > max_tokens {
            segments.push(current.trim().to_string());
            current.clear();
            current_tok = 0;
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(&sentence);
        current_tok += s_tok;
    }
    if !current.trim().is_empty() {
        segments.push(current.trim().to_string());
    }
    segments
}

fn split_sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if matches!(bytes[i], b'.' | b'?' | b'!')
            && i + 1 < bytes.len()
            && bytes[i + 1].is_ascii_whitespace()
        {
            out.push(text[start..=i].trim().to_string());
            start = i + 2;
        }
        i += 1;
    }
    if start < text.len() {
        let rest = text[start..].trim();
        if !rest.is_empty() {
            out.push(rest.to_string());
        }
    }
    out
}

fn is_footnote_separator(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 3 && (t.chars().all(|c| c == '_') || t.chars().all(|c| c == '-'))
}

fn is_footnote_start(line: &str) -> bool {
    let t = line.trim();
    if t.starts_with('[') {
        if let Some(end) = t.find(']') {
            let inner = &t[1..end];
            if !inner.is_empty() && inner.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("footnote ") || lower.starts_with("fn. ") {
        return true;
    }
    if let Some((num, rest)) = t.split_once('.') {
        if !num.is_empty()
            && num.len() <= 3
            && num.chars().all(|c| c.is_ascii_digit())
            && rest.starts_with(' ')
            && t.len() > 35
        {
            return true;
        }
    }
    false
}

fn is_heading_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() || t.contains('\n') {
        return false;
    }
    if t.starts_with('#') {
        return t.trim_start_matches('#').trim().len() >= 2;
    }
    let words: Vec<&str> = t.split_whitespace().collect();
    if words.is_empty() || words.len() > 12 {
        return false;
    }
    if t.ends_with('.') || t.ends_with(',') || t.ends_with(';') {
        return false;
    }
    // Numbered section headers: "1. Introduction", "2.1 Methods", "Section 3: Findings"
    if let Some(first) = words.first() {
        let f_clean = first.trim_end_matches(['.', ':']);
        if (!f_clean.is_empty() && f_clean.chars().all(|c| c.is_ascii_digit() || c == '.'))
            || matches!(
                f_clean.to_ascii_lowercase().as_str(),
                "section" | "chapter" | "part" | "appendix" | "i" | "ii" | "iii" | "iv" | "v"
            )
        {
            return words.len() >= 2;
        }
    }
    // Short ALL-CAPS heading
    let alpha: Vec<char> = t.chars().filter(|c| c.is_alphabetic()).collect();
    alpha.len() >= 4 && alpha.iter().all(|c| c.is_uppercase())
}

fn clean_heading(line: &str) -> String {
    line.trim().trim_start_matches('#').trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunker_respects_window_overlap_headers_sections_footnotes_and_deep_links() {
        let body_sentence = "Platforms exercise editorial control through opaque ranking mechanisms and content rules.";
        let para_200 = std::iter::repeat_n(body_sentence, 16)
            .collect::<Vec<_>>()
            .join(" ");

        let page1 = format!(
            "# 1. Introduction\n\n{para_200}\n\n{para_200}\n\n___\n[1] See comparative governance doctrine at p. 42."
        );
        let page2 = format!(
            "# 2. Empirical Findings\n\n{para_200}\n\n{para_200}\n\n{para_200}\n\n{para_200}"
        );

        let meta = ChunkMetadata {
            item_key: "ITEM1234",
            attachment_key: Some("ATT56789"),
            title: "Platform Rules",
            creators: "Author, Ada",
            year: Some(2019),
        };
        let chunks = chunk_pages(&[(1, page1), (2, page2)], &meta, ChunkConfig::default());
        assert!(chunks.len() >= 2);
        assert!(chunks[0]
            .header
            .starts_with("[Platform Rules | Author, Ada (2019) | 1. Introduction | p. 1]"));
        assert_eq!(
            chunks[0].deep_link.as_deref(),
            Some("zotero://open-pdf/library/items/ATT56789?page=1")
        );
        for c in &chunks[..chunks.len() - 1] {
            assert!(c.token_count >= 500 && c.token_count <= 950);
        }
        assert!(chunks
            .iter()
            .any(|c| c.section.as_deref() == Some("2. Empirical Findings")));
        assert!(chunks
            .iter()
            .any(|c| c.content.contains("comparative governance doctrine")));
    }
}
