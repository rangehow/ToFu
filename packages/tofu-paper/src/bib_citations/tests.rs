use super::*;

#[test]
fn atom_parsing_and_batch_title_planning() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <entry>
<id>http://arxiv.org/abs/2501.00001v2</id>
<published>2025-01-02T00:00:00Z</published>
<updated>2025-01-03T00:00:00Z</updated>
<title>Attention Is   All &amp; Everything</title>
<author><name>Alice Smith</name></author>
  </entry>
</feed>"#;
    let t = parse_arxiv_atom_title(&json!({"xml": xml})).unwrap();
    assert_eq!(t, "Attention Is All & Everything");

    let batch = parse_arxiv_atom_titles_batch(&json!({
        "xml": xml,
        "requested": ["2501.00001"],
    }))
    .unwrap();
    assert_eq!(batch["2501.00001"], "Attention Is All & Everything");

    let verified = parse_arxiv_verify_atom(&json!({
        "xml": xml,
        "entry": {"key": "smith2025", "title": "Attention Is All & Everything", "year": "2025", "authors": ["Alice Smith"]},
    }))
    .unwrap();
    assert_eq!(verified["status"], "verified");
    assert_eq!(verified["evidence"]["doi"], "10.48550/arXiv.2501.00001");

    let missing_author = parse_arxiv_verify_atom(&json!({
        "xml": xml.replace("<author><name>Alice Smith</name></author>", ""),
        "entry": {"key": "smith2025", "title": "Attention Is All & Everything", "authors": ["Alice Smith"]},
    }))
    .unwrap();
    assert_eq!(missing_author["status"], "mismatch");

    for id in [
        "",
        "not-an-id",
        "https://arxiv.org/abs/2501.00001v2junk",
        "2501.００００１",
    ] {
        let row = parse_arxiv_verify_atom(&json!({
            "xml": xml.replace("http://arxiv.org/abs/2501.00001v2", id),
            "entry": {"key": "smith2025", "title": "Attention Is All & Everything"},
        }))
        .unwrap();
        assert_eq!(row["status"], "mismatch", "{row}");
        assert_eq!(row["evidence"]["doi"], "");
    }
}

#[test]
fn citation_audit_card_shapes_suspicious() {
    let none_card = format_citation_audit_card(&json!({"has_suspicious": false})).unwrap();
    assert!(none_card.is_null());

    let card = format_citation_audit_card(&json!({
        "has_suspicious": true,
        "total": 2,
        "counts": {"verified": 1, "suspicious": 1, "unverifiable": 0},
        "suspicious": [{
            "citation": {"arxiv_id": "9999.99999"},
            "evidence": {"reason": "not_found", "checked": "arxiv", "claimed_title": "X", "matched_title": ""},
        }]
    }))
    .unwrap();
    assert_eq!(card["suspicious"][0]["kind"], "arXiv");
    assert_eq!(card["suspicious"][0]["identifier"], "9999.99999");
}

#[test]
fn bib_entry_parsing_deduplication_key_validation_and_malformed_handling() {
    assert_eq!(
        strip_tex_comments("Keep 50\\% here % drop comment\nNext line"),
        "Keep 50\\% here \nNext line"
    );

    let bib = r#"
@comment{ignore me}
@string{icml = "ICML"}
@article{vaswani2017,
  title = {Attention Is All You Need},
  author = {Ashish Vaswani and Noam Shazeer},
  year = {2017},
  doi = {10.48550/arXiv.1706.03762}
}
@inproceedings{vaswani2017,
  title = {Duplicate Entry}
}
@misc{bad key with spaces,
  title = {Malformed Key}
}
@article{missing_comma_entry
  title = {No Comma}
}
@inproceedings{devlin2019,
  title = "BERT: Pre-training of Deep Bidirectional Transformers",
  author = "Jacob Devlin",
  year = 2019
}
"#;
    let (entries, dups) = parse_bib_entries(bib, 100);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].key, "vaswani2017");
    assert_eq!(entries[1].key, "devlin2019");
    assert_eq!(dups, vec!["vaswani2017"]);

    let collected = collect_bib_entries(bib, "refs.bib");
    assert_eq!(collected.len(), 2);
    assert_eq!(collected[0]["doi"], "10.48550/arXiv.1706.03762");
    assert_eq!(collected[0]["year"], "2017");
    assert_eq!(
        collected[1]["title"],
        "BERT: Pre-training of Deep Bidirectional Transformers"
    );

    assert_eq!(validate_key("smith_2025:a").unwrap(), "smith_2025:a");
    let bad_key = validate_key("bad key").unwrap_err();
    assert_eq!(bad_key.error_type, "BuildError");
    assert_eq!(bad_key.code(), Some("invalid_key"));

    let rewritten = rewrite_bibtex_key("@article{old_key,\n  title={Hi}\n}", "new_key").unwrap();
    assert_eq!(bibtex_key_of(&rewritten), "new_key");
}

#[test]
fn bibtex_nested_entry_cannot_shadow_a_cited_record() {
    let bib = r#"@comment{Old example: @article{edition, doi={10.1000/draft}}}
@misc{manual, note={Example @misc{phantom, title={Placeholder}}}}
@article{edition, doi={10.1000/edition}}"#;
    let (heads, duplicates) = parse_bib_entries(bib, MAX_BIB_ENTRIES);
    assert!(duplicates.is_empty(), "{duplicates:?}");
    assert_eq!(heads.len(), 2);
    let entries = collect_bib_entries(bib, "refs.bib");
    assert_eq!(entries[1]["line"], 3);
    assert_eq!(entries[1]["doi"], "10.1000/edition");
}

#[test]
fn bibtex_append_binds_one_record_to_the_requested_key() {
    for bib in [
        "@article{other, title={Not the requested key}}",
        "@article{claim, title={One}} @article{other, title={Two}}",
        "@comment{claim, title={Placeholder}}",
    ] {
        let err = plan_append_bib_entries(
            "",
            &[(bib.into(), "claim".into())],
            MAX_BIB_ENTRIES,
            MAX_BIB_BYTES,
        )
        .unwrap_err();
        assert_eq!(err.code(), Some("bibtex_invalid"));
    }
}

#[test]
fn bibtex_append_refuses_to_reuse_a_key_for_a_different_doi() {
    let incoming = [(
        "@article{smith2024, doi={10.1000/final}}".into(),
        "smith2024".into(),
    )];
    for existing in [
        "@article{smith2024, doi={10.1000/draft}}",
        "@article{smith2024, note={doi={10.1000/final}}}",
        "@article{smith2024, doi={10.1000/final}",
        "@article{smith2024, doi={10.1000/final}}\n@article{smith2024, doi={10.1000/draft}}",
        "@article{smith2024, doi={10.1000/draft}}\n@article{other, doi={10.1000/final}}",
    ] {
        let err = plan_append_bib_entries(existing, &incoming, MAX_BIB_ENTRIES, MAX_BIB_BYTES)
            .unwrap_err();
        assert_eq!(err.code(), Some("bibtex_invalid"), "{existing}");
        assert!(err.message.contains("smith2024"));
    }

    let retry = plan_append_bib_entries(
        "@article{smith2024, doi={https://doi.org/10.1000/FINAL}}",
        &incoming,
        1,
        MAX_BIB_BYTES,
    )
    .unwrap();
    assert_eq!(retry["skipped"], json!(["smith2024"]));
    assert_eq!(retry["addition"], "");

    let aliases = "@article{other, doi={https://doi.org/10.1000/FINAL}}";
    let error = plan_cite_entry(aliases, &incoming[0]).unwrap_err();
    assert_eq!(error.code(), Some("bibtex_invalid"));
    let batch = plan_append_bib_entries(aliases, &incoming, 1, MAX_BIB_BYTES).unwrap();
    assert_eq!(batch["skipped"], json!(["smith2024"]));
}

#[test]
fn bibtex_append_checks_generated_key_collisions_within_a_batch() {
    let article = |doi| {
        synthesize_bibtex(
            &json!({
                "authors": ["Alex Smith"], "year": 2024, "title": "Shared Title", "doi": doi
            }),
            "article",
        )
    };
    let draft = article("10.1000/draft");
    let edition = article("10.1000/final");
    assert_eq!(draft.1, edition.1);
    let err =
        plan_append_bib_entries("", &[draft, edition], MAX_BIB_ENTRIES, MAX_BIB_BYTES).unwrap_err();
    assert_eq!(err.code(), Some("bibtex_invalid"));
}

#[test]
fn bibtex_note_cannot_override_the_claimed_doi() {
    let bib = r#"@article{edition,
        note = {Earlier version, doi = {10.1000/draft}},
        title = {Shared Title}, doi = {10.1000/edition}
    }"#;
    let entries = collect_bib_entries(bib, "refs.bib");
    let draft = json!({"display_name": "Shared Title", "doi": "10.1000/draft"});
    let row = classify_citation(&entries[0], Some(&draft), 1.0);
    assert_eq!(row["status"], "mismatch", "{row}");
    assert_eq!(row["evidence"]["claimed_doi"], "10.1000/edition");
    assert_eq!(row["evidence"]["doi"], "10.1000/draft");
    let edition = json!({"display_name": "Shared Title", "doi": "10.1000/edition"});
    assert_eq!(
        classify_citation(&entries[0], Some(&edition), 1.0)["status"],
        "verified"
    );
}

#[test]
fn bibtex_quoted_examples_supply_no_citation_evidence() {
    let bib = r#"@misc{example,
        note = "Example, doi={10.1000/example}, title={Example Title}",
        url = {https://example.invalid/?doi=10.1000/other}
    }"#;
    let entries = collect_bib_entries(bib, "refs.bib");
    assert_eq!(entries[0]["doi"], "");
    assert_eq!(entries[0]["title"], "");
    let work = json!({"display_name": "Example Title", "doi": "10.1000/example"});
    assert_eq!(
        classify_citation(&entries[0], Some(&work), 1.0)["status"],
        "mismatch"
    );
}

#[test]
fn bibtex_only_top_level_fields_supply_metadata_and_duplicate_dois() {
    let incoming = r#"@article(edition,
        note = "Earlier version ), doi = {10.1000/draft}, title = {Wrong}",
        abstract = {Examples: {author = {Someone}}, year = 1999},
        title = "The {\"O}ther, Revised", author = {Li, Wei and Bo Chen},
        DOI = "10.1000/edition", year = 2024)"#;
    let entries = collect_bib_entries(incoming, "refs.bib");
    assert_eq!(entries[0]["title"], r#"The {\"O}ther, Revised"#);
    assert_eq!(entries[0]["authors"], json!(["Li, Wei", "Bo Chen"]));
    assert_eq!(entries[0]["year"], "2024");
    assert_eq!(entries[0]["doi"], "10.1000/edition");

    let plan = plan_append_bib_entries(
        "@article{draft, doi={10.1000/draft}}",
        &[
            (incoming.into(), "edition".into()),
            (
                "@article{copy, doi={10.1000/EDITION}}".into(),
                "copy".into(),
            ),
        ],
        MAX_BIB_ENTRIES,
        MAX_BIB_BYTES,
    )
    .unwrap();
    assert_eq!(plan["added"], json!(["edition"]));
    assert_eq!(plan["skipped"], json!(["copy"]));
}

#[test]
fn incomplete_bibtex_keeps_the_source_location_without_certifying_partial_fields() {
    let bib = "\n@misc{broken, title={Shared Title}, note={unfinished\n\
               @misc{next, doi={10.1000/next}}";
    let entries = collect_bib_entries(bib, "refs.bib");
    assert_eq!(entries[0]["key"], "broken");
    assert_eq!(entries[0]["source_file"], "refs.bib");
    assert_eq!(entries[0]["line"], 2);
    assert_eq!(entries[0]["title"], "");
    assert_eq!(entries[0]["doi"], "");
    assert_eq!(entries[1]["doi"], "10.1000/next");
    let err = plan_append_bib_entries(
        "",
        &[(bib.into(), "broken".into())],
        MAX_BIB_ENTRIES,
        MAX_BIB_BYTES,
    )
    .unwrap_err();
    assert_eq!(err.code(), Some("bibtex_invalid"));
}

#[test]
fn bibtex_does_not_select_a_partial_or_conflicting_doi() {
    let long_suffix = "a".repeat(2000);
    for claim in [
        format!("doi = {{10.1000/{long_suffix}}}"),
        "doi = {10.1000/draft}, DOI = {10.1000/edition}".into(),
        "note = {No comma before the claim} doi = {10.1000/edition}".into(),
    ] {
        let bib = format!("@misc{{ambiguous, title = {{Shared Title}}, {claim}}}");
        let entries = collect_bib_entries(&bib, "refs.bib");
        assert_eq!(entries[0]["doi"], "");
        assert_eq!(entries[0]["title"], "");
    }
    let same = "@misc{ok, doi={10.1000/Edition}, DOI={https://doi.org/10.1000/edition}}";
    assert_eq!(
        collect_bib_entries(same, "refs.bib")[0]["doi"],
        "10.1000/Edition"
    );
}

#[test]
fn citation_titles_cannot_match_on_a_shared_ascii_fragment_alone() {
    let row = select_and_classify_crossref_items(&json!({
        "entry": {"key": "scan", "title": "AI 医学图像分割", "doi": "10.1000/scan"},
        "by_doi": true,
        "data": {"message": {"title": ["AI 交通流量预测"], "DOI": "10.1000/scan"}},
    }))
    .unwrap();
    assert_eq!(row["status"], "mismatch", "{row}");
    assert_eq!(row["evidence"]["matched_title"], "AI 交通流量预测");
}

#[test]
fn citation_titles_without_ascii_still_require_a_record_identifier() {
    for (id, status) in [("W123", "verified"), ("", "mismatch")] {
        let row = select_and_classify_openalex_results(&json!({
            "entry": {"key": "scan", "title": "医学图像分割"},
            "data": {"results": [{"display_name": "医学图像分割", "id": id}]},
        }))
        .unwrap();
        assert_eq!(row["status"], status, "{row}");
        assert_eq!(row["evidence"]["openalex_id"], id);
        assert_eq!(row["evidence"]["matched_title"], "医学图像分割");
    }
}

#[test]
fn citation_titles_fold_latin_accents_but_keep_distinct_vowels() {
    assert_eq!(normalize_title("  ÉTUDE :  Cœur!"), "etude coeur");
    assert_ne!(normalize_title("दिन"), normalize_title("दीन"));
    assert_eq!(title_similarity("。\u{301}", "。\u{301}"), 0.0);
}

#[test]
fn citation_verification_requires_evidence_for_claimed_year_and_first_author() {
    let entry = collect_bib_entries(
        "@article{edition, title={Same Title}, doi={10.1000/edition},
            author={Smith, Alice}, year={2024}}",
        "refs.bib",
    )
    .remove(0);
    let work = json!({
        "display_name": "Same Title", "doi": "10.1000/edition",
        "publication_year": 2025,
        "authorships": [{"author": {"display_name": "Alice Smith"}}]
    });
    assert_eq!(
        classify_citation(&entry, Some(&work), 1.0)["status"],
        "verified"
    );
    for field in ["authorships", "publication_year"] {
        let mut incomplete = work.clone();
        incomplete[field] = Value::Null;
        for candidate in [&incomplete, &normalize_work(&incomplete)] {
            let row = classify_citation(&entry, Some(candidate), 1.0);
            assert_eq!(row["status"], "mismatch", "{field}: {row}");
            assert_eq!(row["evidence"]["doi"], "10.1000/edition");
        }
    }
}

#[test]
fn citation_verification_cannot_promote_a_later_author() {
    let entry = json!({"key": "edition", "title": "Same Title", "author": "Smith, Alice"});
    let work = json!({
        "display_name": "Same Title", "id": "W123",
        "authorships": [{}, {"author": {"display_name": "Alice Smith"}}]
    });
    let normalized = normalize_work(&work);
    let openalex = select_and_classify_openalex_results(&json!({
        "entry": entry, "data": {"results": [work]},
    }))
    .unwrap();
    let crossref = select_and_classify_crossref_items(&json!({
        "entry": entry,
        "data": {"message": {"items": [{"DOI": "10.1000/edition", "title": ["Same Title"],
            "author": [{}, {"given": "Alice", "family": "Smith"}]}]}},
    }))
    .unwrap();
    for row in [
        openalex,
        crossref,
        classify_citation(&entry, Some(&normalized), 1.0),
    ] {
        assert_eq!(row["status"], "mismatch", "{row}");
        assert_eq!(
            row["evidence"]["matched_authors"],
            json!(["", "Alice Smith"])
        );
    }
    let (bibtex, _) = synthesize_bibtex(&normalized, "article");
    assert!(!bibtex.contains("author ="), "{bibtex}");
}

#[test]
fn citation_verification_needs_comparable_names_when_ascii_folding_loses_the_surname() {
    let entry = json!({"key": "edition", "doi": "10.1000/edition", "author": "李明"});
    for (name, expected) in [("李明", "verified"), ("王伟", "mismatch"), ("", "mismatch")] {
        let work =
            json!({"doi": "10.1000/edition", "authorships": [{"author": {"display_name": name}}]});
        let row = classify_citation(&entry, Some(&work), 1.0);
        assert_eq!(row["status"], expected, "{row}");
    }
}

#[test]
fn citation_verification_requires_the_cited_doi() {
    let entry = json!({"key": "edition", "title": "Same Title", "doi": "10.1000/edition"});
    for doi in ["10.1000/preprint", ""] {
        let row = select_and_classify_crossref_items(&json!({
            "entry": entry,
            "by_doi": true,
            "data": {"message": {"title": ["Same Title"], "DOI": doi}},
        }))
        .unwrap();
        assert_eq!(row["status"], "mismatch", "{row}");
        assert_eq!(row["evidence"]["claimed_doi"], entry["doi"]);
        assert_eq!(row["evidence"]["doi"], doi);
    }
    let absent = classify_citation(&entry, None, 0.0);
    assert_eq!(absent["status"], "not_found");
    assert_eq!(absent["evidence"]["claimed_doi"], entry["doi"]);
    assert_eq!(absent["evidence"]["doi"], "");
}

#[test]
fn normalization_cannot_create_an_identifier_from_an_unrelated_url() {
    let entry = json!({"key": "test", "title": "Shared Evidence"});
    for id in [
        "https://invalid.example/W123",
        "https://openalex.org/extra/W123",
        "W１２３",
    ] {
        let raw = json!({"display_name": "Shared Evidence", "id": id});
        for work in [&raw, &normalize_work(&raw)] {
            let row = classify_citation(&entry, Some(work), 1.0);
            assert_eq!(row["status"], "mismatch", "{row}");
        }
    }
}

#[test]
fn raw_and_normalized_works_need_a_matching_pid() {
    let work = json!({
        "id": "https://openalex.org/W123",
        "display_name": "Same Title",
        "publication_year": 2024,
        "doi": "https://doi.org/10.1000/Edition"
    });
    let mut entry = json!({"key": "edition", "title": "Same Title", "year": "2024"});
    for candidate in [&work, &normalize_work(&work)] {
        for doi in [
            "10.1000/edition",
            "DOI:10.1000/EDITION",
            "http://doi.org/10.1000/Edition",
        ] {
            entry["doi"] = json!(doi);
            let row = classify_citation(&entry, Some(candidate), 1.0);
            assert_eq!(row["status"], "verified", "{row}");
            assert_eq!(row["evidence"]["claimed_doi"], doi);
            assert_eq!(row["evidence"]["doi"], "10.1000/Edition");
            assert_eq!(row["evidence"]["openalex_id"], "W123");
            assert_eq!(row["evidence"]["matched_year"], 2024);
        }
        entry["doi"] = json!("10.1000/preprint");
        assert_eq!(
            classify_citation(&entry, Some(candidate), 1.0)["status"],
            "mismatch"
        );
    }

    let mut no_doi = work;
    no_doi["doi"] = Value::Null;
    assert_eq!(
        classify_citation(&entry, Some(&no_doi), 1.0)["status"],
        "mismatch"
    );
    entry["doi"] = json!("");
    assert_eq!(
        classify_citation(&entry, Some(&no_doi), 1.0)["status"],
        "verified"
    );
    no_doi["id"] = Value::Null;
    assert_eq!(
        classify_citation(&entry, Some(&no_doi), 1.0)["status"],
        "mismatch"
    );
    for invalid in ["10.1000/", "10.1000/not a doi", "2501.00001"] {
        entry["doi"] = json!(invalid);
        no_doi["doi"] = json!(invalid);
        assert_eq!(
            classify_citation(&entry, Some(&no_doi), 1.0)["status"],
            "mismatch"
        );
    }
}

#[test]
fn identifier_kind_arxiv_normalization_and_citation_classification_verdicts() {
    assert_eq!(
        identifier_kind("https://doi.org/10.1145/12345.67890").unwrap(),
        ("doi".into(), "10.1145/12345.67890".into())
    );
    assert_eq!(
        identifier_kind("2401.12345v3").unwrap(),
        ("doi".into(), "10.48550/arXiv.2401.12345".into())
    );
    assert_eq!(
        identifier_kind("w2741809807").unwrap(),
        ("openalex".into(), "W2741809807".into())
    );
    let bad_id = identifier_kind("not-a-valid-pid").unwrap_err();
    assert_eq!(bad_id.code(), Some("citation_query"));

    assert_eq!(
        extract_arxiv_id("https://arxiv.org/pdf/2501.00001v2.pdf").as_deref(),
        Some("2501.00001v2")
    );
    assert_eq!(
        normalize_arxiv_id(&json!("arXiv:2405.12345v4")),
        "2405.12345"
    );

    let entry = json!({
        "key": "smith2024",
        "title": "Sparse Attention for Long Contexts",
        "author": "Alice Smith",
        "year": "2024",
        "doi": "10.1000/sparse"
    });
    let matching_work = json!({
        "id": "https://openalex.org/W12345",
        "display_name": "Sparse Attention for Long Contexts",
        "authorships": [
            {"author": {"display_name": "Alice Smith"}},
            {"author": {"display_name": "Bob Lee"}}
        ],
        "publication_year": 2024,
        "primary_location": {"source": {"display_name": "NeurIPS"}},
        "doi": "https://doi.org/10.1000/sparse",
        "is_retracted": false
    });
    let ok = classify_citation(&entry, Some(&matching_work), 0.99);
    assert_eq!(ok["status"], "verified");
    assert_eq!(ok["evidence"]["openalex_id"], "W12345");
    assert_eq!(ok["evidence"]["matched_venue"], "NeurIPS");
    assert_eq!(classify_citation(&entry, None, 0.0)["status"], "not_found");

    let mut retracted = matching_work.clone();
    retracted["is_retracted"] = json!(true);
    assert_eq!(
        classify_citation(&entry, Some(&retracted), 1.0)["status"],
        "retracted"
    );

    // Year drift beyond tolerance or author surname mismatch yields `mismatch`.
    let mut wrong_year = matching_work.clone();
    wrong_year["publication_year"] = json!(2018);
    assert_eq!(
        classify_citation(&entry, Some(&wrong_year), 1.0)["status"],
        "mismatch"
    );
    let mut wrong_author = matching_work;
    wrong_author["authorships"] = json!([{"author": {"display_name": "Charlie Brown"}}]);
    assert_eq!(
        classify_citation(&entry, Some(&wrong_author), 1.0)["status"],
        "mismatch"
    );
}

#[test]
fn citations_in_optional_notes_keep_their_own_lines() {
    let tex = strip_tex_comments(
        r"\citep*[see \\cite{escaped} % \cite{commented}
  \citeauthor{missing}]{known}",
    );
    assert_eq!(
        citation_keys(&tex).collect::<Vec<_>>(),
        [("known", 1), ("missing", 2)]
    );
}

#[test]
fn starred_citations_resolve_keys_and_locate_missing_ones() {
    let tex = r"% \citep*{commented}
\citet*{known}
\citep*[see] [p.~2]{known, missing}";
    let rows = audit_citations_from_texts(
        &[("main.tex".into(), tex.into())],
        &[("refs.bib".into(), "@misc{known,}".into())],
        &[],
    );
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["code"], "undefined_citation");
    assert_eq!(
        rows[0]["message"],
        "Citation 'missing' has no entry in any .bib file"
    );
    assert_eq!(rows[0]["file"], "main.tex");
    assert_eq!(rows[0]["line"], 3);
}

#[test]
fn starred_citations_in_paged_and_snapshot_audits_ignore_non_keys() {
    let dir = tempfile::tempdir().unwrap();
    let tex = r"\% \Citet *{known}
\citep* [see] % \citep*{commented}
  [p.~2, \citeyearpar[cf.]{nested}]{missing, sibling}
\\citep*{literal} \citep**{invalid} \citepExtra{other}
\\% \citep*{after-break}
\newcommand{\mycite}[1]{\citep*{#1}}";
    std::fs::write(dir.path().join("main.tex"), tex).unwrap();
    std::fs::write(
        dir.path().join("refs.bib"),
        "@misc{known,}\n@misc{sibling,}\n@misc{nested,}",
    )
    .unwrap();

    let plan =
        plan_citation_audit_page(&json!({"base": dir.path(), "main_file": "main.tex"})).unwrap();
    assert_eq!(plan["undefined"], json!(["missing"]));
    assert_eq!(plan["unused"], json!([]));

    let rows = crate::build_runner::audit::audit_citations(
        dir.path(),
        &["main.tex".into(), "refs.bib".into()],
        &[],
    )
    .unwrap();
    let missing: Vec<_> = rows
        .iter()
        .filter(|row| row["code"] == "undefined_citation")
        .collect();
    assert_eq!(missing.len(), 1, "{rows:?}");
    assert_eq!(
        missing[0]["message"],
        "Citation 'missing' has no entry in any .bib file"
    );
    assert_eq!(missing[0]["line"], 2);
    assert!(!rows.iter().any(|row| row["code"] == "unused_bib_entries"));
}

#[test]
fn citation_insertion_ignores_commented_out_citations() {
    let tex = r"Example text % \cite{smith}";
    let plan = plan_insert_cite(tex, "main.tex", "Example text", "smith", "after").unwrap();
    assert_eq!(plan["already_cited"], false);
    assert_eq!(plan["replace"], r"Example text\cite{smith}");
}

#[test]
fn citation_insertion_refuses_a_position_inside_a_comment() {
    for position in ["before", "after"] {
        let err = plan_insert_cite(
            r"Draft \\% Example text\cite{smith}",
            "main.tex",
            "Example text",
            "smith",
            position,
        )
        .unwrap_err();
        assert_eq!(err.code(), Some("anchor_not_found"));
    }
    let tex = r"50\% Example text\Citet*{smith}";
    let plan = plan_insert_cite(tex, "main.tex", "Example text", "smith", "after").unwrap();
    assert_eq!(plan["already_cited"], true);
}

#[test]
fn citation_insertion_keeps_the_source_window_and_requires_a_visible_cite() {
    let before = format!("% {}\\cite{{smith}}\nExample text", "文".repeat(160));
    let after = format!("Example text % {}\n\\cite{{smith}}", "文".repeat(160));
    for (text, position) in [
        (before.as_str(), "before"),
        (after.as_str(), "after"),
        (r"Example text\nocite{smith}", "after"),
        (r"Example text\\cite{smith}", "after"),
    ] {
        let plan = plan_insert_cite(text, "main.tex", "Example text", "smith", position).unwrap();
        assert_eq!(plan["already_cited"], false, "{text}");
    }
}

#[test]
fn citation_insertion_recognizes_existing_biblatex_citations() {
    let tex = r"\parencite[see] % earlier edition
        [p.~7]{other, smith} Example text";
    let plan = plan_insert_cite(tex, "main.tex", "Example text", "smith", "before").unwrap();
    assert_eq!(plan["already_cited"], true);
    assert_eq!(plan["replace"], "");
}

#[test]
fn citation_insertion_preserves_numeric_natbib_references() {
    let tex = r"Example text~\citenum{smith}";
    let plan = plan_insert_cite(tex, "main.tex", "Example text", "smith", "after").unwrap();
    assert_eq!(plan["already_cited"], true);
    assert_eq!(citation_keys(tex).collect::<Vec<_>>(), [("smith", 1)]);
}

#[test]
fn citation_insertion_compares_whole_keys_including_punctuation() {
    let cited = |source: &str, key: &str| {
        plan_insert_cite(source, "main.tex", "Example text", key, "after").unwrap()["already_cited"]
            .as_bool()
            .unwrap()
    };
    assert!(!cited(r"Example text\cite{smith:2024}", "smith"));
    assert!(!cited(r"Example text\cite{pre-smith}", "smith"));
    assert!(cited(
        r"Example text\citep[p. 3]{first, smith:2024, final}",
        "smith:2024"
    ));
    assert!(cited(r"Example text\cite{last-}", "last-"));
    let long_list = format!(r"Example text\cite{{smith,{}}}", "other,".repeat(30));
    assert!(cited(&long_list, "smith"));
}

#[test]
fn citation_audits_detect_the_same_key_in_separate_bibliographies() {
    let dir = tempfile::tempdir().unwrap();
    let tex = [("main.tex".to_owned(), r"\cite{shared}".to_owned())];
    let bib = [
        (
            "a.bib".to_owned(),
            "@comment{Example @misc{ghost,}}\n@article{shared, doi={10.1000/one}}".to_owned(),
        ),
        (
            "b.bib".to_owned(),
            "@article{shared, doi={10.1000/two}}".to_owned(),
        ),
        ("c.bib".to_owned(), "@misc{shared,}".to_owned()),
    ];
    let mut files = Vec::new();
    for (path, text) in tex.iter().chain(&bib) {
        std::fs::write(dir.path().join(path), text).unwrap();
        files.push(path.clone());
    }
    let plan =
        plan_citation_audit_page(&json!({"base": dir.path(), "main_file": "main.tex"})).unwrap();
    assert_eq!(plan["duplicates"], json!(["shared"]));
    assert_eq!(plan["unused"], json!([]));
    let source = audit_citations_from_texts(&tex, &bib, &[]);
    let frozen = crate::build_runner::audit::audit_citations(dir.path(), &files, &[]).unwrap();
    for rows in [&source, &frozen] {
        assert_eq!(rows.len(), 1, "source: {source:?}, frozen: {frozen:?}");
        assert_eq!(rows[0]["code"], "duplicate_bib_key");
        assert_eq!(rows[0]["severity"], "warning");
        assert_eq!(rows[0]["file"], "a.bib");
        assert_eq!(rows[0]["line"], 2);
        assert!(rows[0]["message"].as_str().unwrap().contains("b.bib:1"));
    }
}

#[test]
fn local_duplicates_do_not_hide_a_conflicting_bibliography() {
    let rows = audit_citations_from_texts(
        &[("main.tex".into(), r"\cite{shared}".into())],
        &[
            ("a.bib".into(), "@misc{shared,}\n@misc{shared,}".into()),
            ("b.bib".into(), "\n@article{shared,}".into()),
        ],
        &[],
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["file"], "a.bib");
    assert_eq!(rows[0]["line"], 1);
    assert!(rows[0]["message"].as_str().unwrap().contains("b.bib:2"));
}

#[test]
fn grouped_cross_references_preserve_single_keys_and_locations() {
    let rows = audit_citations_from_texts(
        &[(
            "main.tex".into(),
            "\\label{sec:a,b} \\label{tab:b}\n\\ref{sec:a,b} \\Cref*{tab:b, tab:c}".into(),
        )],
        &[],
        &[],
    );
    let refs: Vec<_> = rows
        .iter()
        .filter(|r| r["code"] == "undefined_reference")
        .collect();
    assert_eq!(refs.len(), 1, "{refs:?}");
    assert!(refs[0]["message"].as_str().unwrap().contains("tab:c"));
    assert_eq!(refs[0]["line"], 2);
}

#[test]
fn bib_append_cite_insertion_source_audit_and_path_confinement() {
    let existing = "@article{k1,\n  title={One},\n  doi={10.1000/one}\n}\n";
    let plan = plan_append_bib_entries(
        existing,
        &[
            ("@article{k1,\n  title={Dup Key}\n}".into(), "k1".into()),
            (
                "@article{k2,\n  title={Dup DOI},\n  doi={10.1000/ONE}\n}".into(),
                "k2".into(),
            ),
            (
                "@article{k3,\n  title={Fresh},\n  doi={10.1000/three}\n}".into(),
                "k3".into(),
            ),
        ],
        100,
        1024 * 1024,
    )
    .unwrap();
    assert_eq!(plan["added"], json!(["k3"]));
    assert_eq!(plan["skipped"], json!(["k1", "k2"]));
    assert!(plan["addition"].as_str().unwrap().contains("@article{k3,"));

    // Citation insertion handles unique anchor, already-cited idempotency, and ambiguity refusal.
    let tex =
        "Transformers changed sequence modeling fundamentally.\nSecond line repeats unique phrase.";
    let inserted = plan_insert_cite(
        tex,
        "sections/intro.tex",
        "sequence modeling fundamentally",
        "vaswani2017",
        "after",
    )
    .unwrap();
    assert_eq!(inserted["already_cited"], false);
    assert_eq!(
        inserted["replace"],
        "sequence modeling fundamentally\\cite{vaswani2017}"
    );

    let already = plan_insert_cite(
        "Transformers changed sequence modeling fundamentally\\cite{vaswani2017}.",
        "sections/intro.tex",
        "sequence modeling fundamentally",
        "vaswani2017",
        "after",
    )
    .unwrap();
    assert_eq!(already["already_cited"], true);

    let ambig = plan_insert_cite(
        "repeated phrase here and repeated phrase here again",
        "main.tex",
        "repeated phrase here",
        "k1",
        "after",
    )
    .unwrap_err();
    assert_eq!(ambig.code(), Some("anchor_ambiguous"));

    let non_tex =
        plan_insert_cite("text", "notes.md", "some long anchor", "k1", "after").unwrap_err();
    assert_eq!(non_tex.code(), Some("source_path"));

    // Source-level audit catches missing citations, missing refs, and duplicate bib keys.
    let audit = audit_citations_from_texts(
        &[(
            "main.tex".into(),
            "See \\cite{known,missing_cite} and \\ref{sec:missing} % \\cite{commented}\n\\label{sec:ok}".into(),
        )],
        &[(
            "refs.bib".into(),
            "@article{known, title={A}}\n@article{known, title={B}}\n".into(),
        )],
        &[],
    );
    assert!(audit.iter().any(|r| r["code"] == "undefined_citation"
        && r["message"].as_str().unwrap().contains("missing_cite")));
    assert!(audit.iter().any(|r| r["code"] == "undefined_reference"
        && r["message"].as_str().unwrap().contains("sec:missing")));
    assert!(audit
        .iter()
        .any(|r| r["code"] == "duplicate_bib_key"
            && r["message"].as_str().unwrap().contains("known")));
    assert!(!audit
        .iter()
        .any(|r| r["message"].as_str().unwrap().contains("commented")));

    // Safe relative path rejects traversal outside workspace root.
    let dir = tempfile::tempdir().unwrap();
    let escape = citation_safe_rel_path(&json!({
        "base": dir.path().to_string_lossy(),
        "rel_path": "../escape.bib",
    }))
    .unwrap_err();
    assert_eq!(escape.code(), Some("source_path"));
}

#[cfg(unix)]
#[test]
fn citation_snapshot_rejects_symlink_sources() {
    use std::os::unix::fs::symlink;

    for name in ["refs.bib", "main.tex"] {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join(name);
        std::fs::write(&target, "secret").unwrap();
        symlink(&target, dir.path().join(name)).unwrap();
        let err = snapshot_citation_sources_fs(dir.path().to_str().unwrap(), name).unwrap_err();
        assert_eq!(err.code(), Some("source_path"), "{name}");

        let dangling_dir = tempfile::tempdir().unwrap();
        symlink(
            dangling_dir.path().join("missing-target"),
            dangling_dir.path().join(name),
        )
        .unwrap();
        let err =
            snapshot_citation_sources_fs(dangling_dir.path().to_str().unwrap(), name).unwrap_err();
        assert_eq!(err.code(), Some("source_path"), "{name}");
    }
}

#[cfg(unix)]
#[test]
fn citation_snapshot_rejects_fifo_without_blocking() {
    use std::sync::mpsc;
    use std::time::Duration;

    for name in ["refs.bib", "main.tex"] {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join(name);
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");

        let base = dir.path().to_string_lossy().into_owned();
        let (tx, rx) = mpsc::channel();
        let fifo_clone = fifo.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(snapshot_citation_sources_fs(&base, name));
        });
        let result = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(result) => result,
            Err(_) => {
                let _ = rustix::fs::open(
                    &fifo_clone,
                    rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                let _ = handle.join();
                panic!("citation snapshot blocked on FIFO {name}");
            }
        };
        let _ = handle.join();
        let err = result.unwrap_err();
        assert_eq!(err.code(), Some("source_path"), "{name}");
    }
}

#[cfg(unix)]
#[test]
fn citation_walk_does_not_descend_into_symlinked_directories() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("hidden.bib"), "@misc{hidden,}").unwrap();
    std::fs::write(dir.path().join("visible.bib"), "@misc{visible,}").unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("linked")).unwrap();
    let found =
        citation_walk_sources_fs(dir.path().to_str().unwrap(), &[".bib".to_string()], false)
            .unwrap();
    assert_eq!(found, vec!["visible.bib".to_string()]);
}

#[test]
fn citation_snapshot_enforces_per_file_read_budget() {
    for (name, cap) in [
        ("refs.bib", MAX_BIB_BYTES),
        ("main.tex", CITATION_MAX_TEX_BYTES),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(dir.path().join(name)).unwrap();
        file.set_len((cap + 1) as u64).unwrap();
        let err = snapshot_citation_sources_fs(dir.path().to_str().unwrap(), name).unwrap_err();
        assert_eq!(err.code(), Some("source_limit"), "{name}");
        assert!(
            err.message.contains(&format!("{cap}-byte read budget")),
            "{name}: {}",
            err.message
        );
    }
}

#[cfg(unix)]
#[test]
fn citation_safe_join_rejects_symlinked_parents_dangling_targets_and_trailing_dotdot() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), root.path().join("linked_dir")).unwrap();
    symlink(
        outside.path().join("does_not_exist.bib"),
        root.path().join("dangling.bib"),
    )
    .unwrap();

    for bad in [
        "linked_dir/new_file.bib",
        "linked_dir/nested/new_file.bib",
        "dangling.bib",
        "sub/..",
        "sub/a/..",
        "C:/evil.bib",
        "a\0b.bib",
    ] {
        let err = citation_safe_join_fs(root.path().to_str().unwrap(), bad).unwrap_err();
        assert_eq!(err.code(), Some("source_path"), "must reject {bad:?}");
    }

    // Legitimate non-existent nested file under real parent directory succeeds.
    std::fs::create_dir_all(root.path().join("refs")).unwrap();
    let (rel, target) =
        citation_safe_join_fs(root.path().to_str().unwrap(), "refs/new.bib").unwrap();
    assert_eq!(rel, "refs/new.bib");
    assert!(target.starts_with(std::fs::canonicalize(root.path()).unwrap()));
}

#[cfg(unix)]
#[test]
fn citation_walk_require_complete_rejects_symlinked_directories_and_files() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("hidden.bib"), "@misc{h,}").unwrap();
    std::fs::write(root.path().join("visible.bib"), "@misc{v,}").unwrap();
    symlink(outside.path(), root.path().join("linked_dir")).unwrap();

    // require_complete=true must FAIL CLOSED on symlinked directories (not dead-code skip).
    let dir_err =
        citation_walk_sources_fs(root.path().to_str().unwrap(), &[".bib".to_string()], true)
            .unwrap_err();
    assert_eq!(dir_err.code(), Some("source_path"));

    // require_complete=true also rejects symlinked source files.
    let root2 = tempfile::tempdir().unwrap();
    symlink(
        outside.path().join("hidden.bib"),
        root2.path().join("linked.bib"),
    )
    .unwrap();
    let file_err =
        citation_walk_sources_fs(root2.path().to_str().unwrap(), &[".bib".to_string()], true)
            .unwrap_err();
    assert_eq!(file_err.code(), Some("source_path"));
}

#[test]
fn bibtex_escaping_year_validation_and_escaped_quotes_in_quoted_fields() {
    // Balanced braces preserved; unmatched braces stripped; `% & # _` escaped.
    assert_eq!(
        escape_bibtex_field("{BERT}: 100% Gain on A & B #1 foo_bar"),
        r"{BERT}: 100\% Gain on A \& B \#1 foo\_bar"
    );
    assert_eq!(
        escape_bibtex_field("Title}, note = {Injected"),
        "Title, note = Injected"
    );

    // Malicious `year` string must not inject BibTeX fields.
    let work = json!({
        "title": "{Transformer} & 50% Speedup",
        "authors": ["Ada Lovelace"],
        "year": "2025},\n  note = {injected",
        "venue": "ICML_2025",
    });
    let (bib, _) = synthesize_bibtex(&work, "article");
    assert!(!bib.contains("injected"), "year injection leaked: {bib}");
    assert!(
        !bib.contains("year ="),
        "invalid year must be omitted: {bib}"
    );
    assert!(bib.contains(r"{Transformer} \& 50\% Speedup"), "{bib}");
    assert!(bib.contains(r"ICML\_2025"), "{bib}");

    // `\"` inside quoted BibTeX fields must not prematurely terminate the string.
    let quoted_bib = r#"@article{muller2024,
  author = "M\"uller, Hans",
  title = "Robust \"Quoted\" Evaluation",
  year = "2024",
  doi = "10.1000/muller2024"
}"#;
    let records: Vec<_> = bib_records(quoted_bib).collect();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].entry.key, "muller2024");
    let fields = records[0]
        .fields
        .as_ref()
        .expect("quoted fields with \\\" must parse cleanly");
    assert_eq!(fields.get("author").copied(), Some(r#"M\"uller, Hans"#));
    assert_eq!(
        fields.get("title").copied(),
        Some(r#"Robust \"Quoted\" Evaluation"#)
    );
    assert_eq!(fields.get("year").copied(), Some("2024"));
    assert_eq!(fields.get("doi").copied(), Some("10.1000/muller2024"));
}
