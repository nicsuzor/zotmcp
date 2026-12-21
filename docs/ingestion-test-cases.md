# Ingestion & Deduplication Matcher Test Cases

Fixed 18-case benchmark (`T01`–`T08`, `M1`–`M6`, `N1`–`N4`) specifying expected resolution, PDF attachment, and deduplication behavior for `ingest_work`. Implemented hermetically with local mock servers in `tests/ingest_benchmark_18_cases.rs`.

## A. Positive Ingestion Cases (`T01`–`T08`)

- **T01 — DOI journal article, OA PDF (pre-existing item with DOI only in `Extra`)**: Poell, Nieborg, van Dijck 2019, *Platformisation*, Internet Policy Review 8(4), DOI `10.14763/2019.4.1425`; OA PDF `https://policyreview.info/pdf/policyreview-2019-4-1425.pdf`.
  - **Expected**: Record + stored PDF. When the library already holds this work with no `DOI` column value (DOI sitting only in `Extra`, URL `policyreview.info/concepts/platformisation`), `ingest_work` must match the existing item rather than creating a duplicate (see `M6`).
- **T02 — DOI book, no lawful PDF**: Ng 2025, *Combatting the Code*, Cambridge UP, DOI `10.1017/9781009599207` (Unpaywall `is_oa: false`).
  - **Expected**: Clean metadata record (`status: "partial"`), no PDF, zero `linked_url` attachments, no error.
- **T03 — URL-only webpage**: `https://santaclaraprinciples.org/` (webpage; no authors).
  - **Expected**: Webpage record with that URL; subsequent re-ingest of the normalized URL deduplicates cleanly.
- **T04 — ISBN book**: Matsuda 1996, *Where Is Your Body? And Other Essays on Race, Gender, and the Law*, Beacon Press, ISBN `9780807043011`.
  - **Expected**: Book record from ISBN; no PDF.
- **T05 — SSRN work matching existing law-review record**: Klonick, *The New Governors*, SSRN DOI `10.2139/ssrn.2937985` / `https://papers.ssrn.com/sol3/papers.cfm?abstract_id=2937985`.
  - **Expected**: When the library already holds the Harvard Law Review version, `ingest_work` must match that existing item rather than create a duplicate (`M4`), even when upstream SSRN translation/API routes return `500`/`501`.
- **T06 — No-DOI law article on AustLII (absent from library)**: Mason and Czapski, *Regulating Cyber-Racism*, (2017) 41(1) Melbourne University Law Review 284, `https://www.austlii.edu.au/au/journals/MULR/2017/26.html`.
  - **Expected**: New record with law-review fields and no DOI (OpenAlex lacks DOI/journal container and AustLII blocks automated fetches; citation parser supplies container metadata).
- **T07 — No lawful PDF + WAF 403 HTML**: Same DOI book fixture as `T02` when a publisher host returns HTTP 403 HTML.
  - **Expected**: Clean `status: "partial"` metadata record with zero `linked_url` attachments and no HTML stored as a PDF.
- **T08 — Reference absent from OpenAlex, Scopus, and arXiv**: Pappalardo and Suzor 2018, *The Liability of Australian Online Intermediaries*, 40(4) Sydney Law Review 469.
  - **Expected**: Citation parser resolves bibliographic fields and matches the existing library record (which carries an AustLII `/SydLawRw/2018/19.pdf` URL).

## B. Positive Match Controls (`M1`–`M6`)

The deduplicating matcher **must** find the existing item in each case:

- **M1 — Exact DOI match**: Gorwa 2019, *What is platform governance?*, DOI `10.1080/1369118X.2019.1573914` -> matches existing record by normalized DOI (case-insensitive).
- **M2 — DOI input vs URL-only library record**: Picker 2012, *Private Digital Libraries and Orphan Works*, Berkeley Tech LJ 27(3) 1259, DOI `10.15779/z38140w` -> matches existing library record that holds only a HeinOnline URL and no DOI.
- **M3 — Same work via different URL**: Pappalardo and Suzor 2018 supplied as `http://classic.austlii.edu.au/au/journals/SydLawRw/2018/20.pdf` -> matches existing record stored with `/19.pdf`.
- **M4 — Uppercase title + subtitle/year drift**: Klonick 2018, *The New Governors* (from SSRN DOI) -> matches existing library record whose title is uppercase and carries a subtitle.
- **M5 — Editorial prefix mismatch**: Gillespie 2020, *Content moderation, AI, and the question of scale*, DOI `10.1177/2053951720943234` (with DOI withheld) -> matches existing library record whose title carries a `"Commentary:"` prefix.
- **M6 — DOI stored only in `Extra`**: `T01` with `items.doi` null and DOI present only in `Extra` -> matches existing record.

## C. Negative Match Controls (`N1`–`N4`)

Matcher inputs only (with DOI withheld when testing title/author disambiguation). The matcher **must not** cross-match distinct works:

- **N1 — Near-duplicate titles**: Celeste 2019, *Digital constitutionalism: a new systematic theorisation* must match only itself and **must not** match Suzor 2018 (*Digital constitutionalism: Using the rule of law...*) or Celeste 2018 (*"Digital constitutionalism": Mapping the constitutional response...*).
- **N2 — Same first author and year, different works**: Three 2018 works sharing an author/year must each match only themselves and never cross-match when absent:
  - Suzor 2018, *Digital constitutionalism: Using the rule of law...*
  - Suzor, Van Geelen, West 2018, *Evaluating the legitimacy of platform governance*, DOI `10.1177/1748048518757142`
  - Pappalardo and Suzor 2018, *The Liability of Australian Online Intermediaries*
- **N3 — Same first author, adjacent years**: Gillespie 2020 (*Content moderation, AI, and the question of scale*), Gillespie 2022 (*Do Not Recommend?*, DOI `10.1177/20563051221117552`), and Crawford and Gillespie 2016 (DOI `10.1177/1461444814543163`) must not cross-match.
- **N4 — Genuinely new works**: Ng 2025 (`T02`) and Mason and Czapski 2017 (`T06`) must match nothing in a pre-populated library and create new items.
