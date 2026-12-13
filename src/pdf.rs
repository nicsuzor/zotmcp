//! Single-pass pure-Rust PDF page extractor via `lopdf` with optional Mistral OCR fallback.

use async_trait::async_trait;
use base64::Engine;
use lopdf::Document;
use opentelemetry::Context;
use serde::{Deserialize, Serialize};

use crate::error::{Result, ZotError};
use crate::telemetry::TracedHttpClient;

/// Default character-per-page threshold below which OCR fallback is triggered.
pub const DEFAULT_MIN_AVG_CHARS_PER_PAGE: f64 = 100.0;

/// Extracted page-by-page text and coverage statistics for a PDF document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PdfExtraction {
    /// `(1-based page_num, clean_text)` pairs across all pages.
    pub pages: Vec<(u32, String)>,
    pub total_pages: u32,
    pub indexed_pages: u32,
    pub indexed_chars: u64,
    pub used_ocr: bool,
}

impl PdfExtraction {
    pub fn avg_chars_per_page(&self) -> f64 {
        if self.total_pages == 0 {
            0.0
        } else {
            self.indexed_chars as f64 / f64::from(self.total_pages)
        }
    }

    /// Concatenated full text separated by form-feed/newlines for Zotero fulltext writeback.
    pub fn combined_text(&self) -> String {
        self.pages
            .iter()
            .filter(|(_, text)| !text.is_empty())
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// Optional async OCR backend for scanned or image-only PDFs.
#[async_trait]
pub trait OcrProvider: Send + Sync {
    async fn extract_ocr_pages(&self, pdf_bytes: &[u8], cx: &Context)
        -> Result<Vec<(u32, String)>>;
}

/// Mistral OCR (`mistral-ocr-latest` / configurable endpoint) implementation using `TracedHttpClient`.
#[derive(Debug, Clone)]
pub struct MistralOcrProvider {
    http: TracedHttpClient,
    api_key: String,
    base_url: String,
    model: String,
}

impl MistralOcrProvider {
    pub fn new(
        http: TracedHttpClient,
        api_key: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        Self {
            http,
            api_key: api_key.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            model: "mistral-ocr-latest".to_string(),
        }
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }
}

#[derive(Deserialize)]
struct MistralOcrResponse {
    #[serde(default)]
    pages: Vec<MistralOcrPage>,
}

#[derive(Deserialize)]
struct MistralOcrPage {
    index: usize,
    #[serde(default)]
    markdown: String,
}

#[async_trait]
impl OcrProvider for MistralOcrProvider {
    async fn extract_ocr_pages(
        &self,
        pdf_bytes: &[u8],
        cx: &Context,
    ) -> Result<Vec<(u32, String)>> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(pdf_bytes);
        let data_uri = format!("data:application/pdf;base64,{encoded}");
        let url = format!("{}/ocr", self.base_url);
        let payload = serde_json::json!({
            "model": self.model,
            "document": {
                "type": "document_url",
                "document_url": data_uri
            }
        });
        let req = self
            .http
            .request(reqwest::Method::POST, &url)?
            .bearer_auth(&self.api_key)
            .json(&payload)
            .build()?;
        let resp = self.http.execute(req, cx).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status: status.as_u16(),
                message: format!("Mistral OCR failed: {body}"),
            });
        }
        let parsed: MistralOcrResponse = resp.json().await?;
        let mut pages: Vec<(u32, String)> = parsed
            .pages
            .into_iter()
            .map(|p| ((p.index + 1) as u32, clean_extracted_text(&p.markdown)))
            .collect();
        pages.sort_by_key(|(num, _)| *num);
        Ok(pages)
    }
}

/// Extract per-page clean text in a single pass over an in-memory PDF via `lopdf`.
pub fn extract_pdf_pages(pdf_bytes: &[u8]) -> Result<PdfExtraction> {
    let doc = Document::load_mem(pdf_bytes)
        .map_err(|e| ZotError::Pdf(format!("failed to parse PDF: {e}")))?;
    let page_map = doc.get_pages();
    let total_pages = page_map.len() as u32;
    let mut pages = Vec::with_capacity(page_map.len());
    let mut indexed_pages = 0u32;
    let mut indexed_chars = 0u64;

    for &page_num in page_map.keys() {
        let raw = match doc.extract_text(&[page_num]) {
            Ok(txt) => txt,
            Err(err) => {
                tracing::warn!(page_num, error = %err, "failed to extract text from PDF page");
                String::new()
            }
        };
        let clean = clean_extracted_text(&raw);
        let char_count = clean.chars().count() as u64;
        if char_count > 0 {
            indexed_pages += 1;
            indexed_chars += char_count;
        }
        pages.push((page_num, clean));
    }

    Ok(PdfExtraction {
        pages,
        total_pages,
        indexed_pages,
        indexed_chars,
        used_ocr: false,
    })
}

/// Run pure-Rust `lopdf` extraction and optionally invoke `OcrProvider` when text density is low.
pub async fn extract_pdf_with_ocr_fallback(
    pdf_bytes: &[u8],
    ocr: Option<&dyn OcrProvider>,
    min_avg_chars_per_page: f64,
    cx: &Context,
) -> Result<PdfExtraction> {
    let mut extraction = extract_pdf_pages(pdf_bytes)?;
    if extraction.total_pages > 0 && extraction.avg_chars_per_page() < min_avg_chars_per_page {
        if let Some(provider) = ocr {
            match provider.extract_ocr_pages(pdf_bytes, cx).await {
                Ok(ocr_pages) if !ocr_pages.is_empty() => {
                    let ocr_chars: u64 = ocr_pages
                        .iter()
                        .map(|(_, t)| t.chars().count() as u64)
                        .sum();
                    if ocr_chars > extraction.indexed_chars {
                        let ocr_indexed_pages =
                            ocr_pages.iter().filter(|(_, t)| !t.is_empty()).count() as u32;
                        let total_pages = extraction.total_pages.max(ocr_pages.len() as u32);
                        extraction = PdfExtraction {
                            pages: ocr_pages,
                            total_pages,
                            indexed_pages: ocr_indexed_pages,
                            indexed_chars: ocr_chars,
                            used_ocr: true,
                        };
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "OCR fallback failed; keeping lopdf extraction");
                }
            }
        }
    }
    Ok(extraction)
}

/// Normalize PDF-extracted text: repair common ligatures, strip control chars, preserve structure.
pub fn clean_extracted_text(raw: &str) -> String {
    let replaced = raw
        .replace('\0', "")
        .replace('\u{fb00}', "ff")
        .replace('\u{fb01}', "fi")
        .replace('\u{fb02}', "fl")
        .replace('\u{fb03}', "ffi")
        .replace('\u{fb04}', "ffl")
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    let mut lines: Vec<String> = Vec::new();
    let mut blank_run = 0usize;
    for raw_line in replaced.lines() {
        let mut line = String::with_capacity(raw_line.len());
        let mut prev_ws = false;
        for ch in raw_line.chars() {
            if ch.is_control() && ch != '\t' {
                continue;
            }
            if ch == ' ' || ch == '\t' {
                if !prev_ws {
                    line.push(' ');
                    prev_ws = true;
                }
            } else {
                line.push(ch);
                prev_ws = false;
            }
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run == 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            blank_run = 0;
            // Re-join soft line-break hyphenation when followed by lowercase next line
            if let Some(prev) = lines.last_mut() {
                if prev.ends_with('-')
                    && prev.len() >= 2
                    && prev
                        .chars()
                        .rev()
                        .nth(1)
                        .is_some_and(|c| c.is_ascii_alphabetic())
                    && trimmed
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_lowercase())
                {
                    prev.pop();
                    prev.push_str(trimmed);
                    continue;
                }
            }
            lines.push(trimmed.to_string());
        }
    }
    lines.join("\n").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Object, Stream};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn build_two_page_pdf(page1_text: &str, page2_text: &str) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_id,
            },
        });

        let make_page = |doc: &mut Document, txt: &str| {
            let content = Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 12.into()]),
                    Operation::new("Td", vec![50.into(), 700.into()]),
                    Operation::new("Tj", vec![Object::string_literal(txt)]),
                    Operation::new("ET", vec![]),
                ],
            };
            let stream_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
            doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                "Contents" => stream_id,
                "Resources" => resources_id,
            })
        };

        let p1 = make_page(&mut doc, page1_text);
        let p2 = make_page(&mut doc, page2_text);
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![p1.into(), p2.into()],
                "Count" => 2,
            }),
        );
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    #[test]
    fn extracts_multi_page_pdf_text_and_counts() {
        let bytes = build_two_page_pdf(
            "Introduction to Governance on Page One",
            "Empirical Analysis on Page Two",
        );
        let res = extract_pdf_pages(&bytes).unwrap();
        assert_eq!(res.total_pages, 2);
        assert_eq!(res.indexed_pages, 2);
        assert!(!res.used_ocr);
        assert!(res.pages[0].1.contains("Page One"));
        assert!(res.pages[1].1.contains("Page Two"));
        assert!(res.indexed_chars > 40);
    }

    #[tokio::test]
    async fn invokes_ocr_fallback_when_density_is_low() {
        let empty_pdf = build_two_page_pdf("", "");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let _ = socket.read(&mut buf).await.unwrap();
            let body = r#"{"pages":[{"index":0,"markdown":"Scanned page one text recovered cleanly by OCR."},{"index":1,"markdown":"Scanned page two text recovered."}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });

        let http = TracedHttpClient::new(None).unwrap();
        let ocr = MistralOcrProvider::new(http, "test-key", format!("http://{addr}"));
        let res = extract_pdf_with_ocr_fallback(
            &empty_pdf,
            Some(&ocr),
            DEFAULT_MIN_AVG_CHARS_PER_PAGE,
            &Context::new(),
        )
        .await
        .unwrap();
        assert!(res.used_ocr);
        assert_eq!(res.indexed_pages, 2);
        assert!(res.pages[0].1.contains("OCR"));
    }
}
