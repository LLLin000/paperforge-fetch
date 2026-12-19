use paperforge_fetch::domain::{
    Artifact, Format, OutcomeStatus, PaperRef, PaperResult, ProviderId, Verification,
};
use paperforge_fetch::format_adapter::{
    adapt_result_for_paperforge, ensure_pdf, export_for_paperforge, extract_canonical_from_html,
    extract_canonical_from_jats, render_markdown, synthesize_pdf_from_canonical, EnsurePdfOptions,
    PdfOrigin, PdfSynthEngine, CANONICAL_FULLTEXT_SCHEMA, EXPORT_BUNDLE_SCHEMA,
};
use paperforge_fetch::verify;
use tempfile::TempDir;

const SAMPLE_JATS_XML: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<article>
  <front>
    <journal-meta>
      <journal-title-group><journal-title>Journal of Orthopaedic Translation</journal-title></journal-title-group>
    </journal-meta>
    <article-meta>
      <article-id pub-id-type="doi">10.1002/adhm.201400760</article-id>
      <article-id pub-id-type="pmc">PMC4567890</article-id>
      <title-group><article-title>Biomimetic Scaffold for Rotator Cuff Tendon Regeneration</article-title></title-group>
      <contrib-group>
        <contrib contrib-type="author"><name><surname>Wang</surname><given-names>Wei</given-names></name></contrib>
        <contrib contrib-type="author"><name><surname>Chen</surname><given-names>Lin</given-names></name></contrib>
      </contrib-group>
      <pub-date><year>2024</year></pub-date>
      <abstract><p>Biomimetic scaffolds improve tendon-to-bone enthesis healing across longitudinal follow-up.</p></abstract>
    </article-meta>
  </front>
  <body>
    <sec>
      <title>Introduction</title>
      <p>Rotator cuff tears show high retear rates without biological augmentation of the enthesis interface.</p>
    </sec>
    <sec>
      <title>Results</title>
      <p>Biomechanical load-to-failure increased by 48 percent at 12 weeks compared with suture repair alone.</p>
    </sec>
  </body>
  <back>
    <ref-list>
      <ref id="R1"><mixed-citation>Smith A. Tendon enthesis biology. 2022.</mixed-citation></ref>
    </ref-list>
  </back>
</article>"#;

const SAMPLE_HTML: &[u8] = br#"<!doctype html>
<html>
<head>
  <title>Bone and Joint Arthroscopic Repair Outcomes</title>
  <meta name="citation_doi" content="10.1302/0301-620x.91b12.22370">
  <meta name="citation_author" content="Miller, Robert">
  <meta name="citation_publication_date" content="2023">
  <meta name="citation_journal_title" content="Bone &amp; Joint Journal">
</head>
<body>
  <article>
    <h1>Bone and Joint Arthroscopic Repair Outcomes</h1>
    <p>DOI: 10.1302/0301-620x.91b12.22370</p>
    <section>
      <h2>Methods</h2>
      <p>We evaluated 142 consecutive patients undergoing arthroscopic rotator cuff repair with five-year clinical and MRI assessment.</p>
    </section>
    <section>
      <h2>Conclusion</h2>
      <p>Functional shoulder scores improved significantly and remained durable at five years.</p>
    </section>
  </article>
</body>
</html>"#;

#[test]
fn jats_xml_converts_to_canonical_markdown_blocks_and_verified_pdf() {
    let expected = PaperRef {
        doi: Some("10.1002/adhm.201400760".into()),
        title: Some("Biomimetic Scaffold for Rotator Cuff Tendon Regeneration".into()),
        year: Some(2024),
        ..Default::default()
    };
    let canonical = extract_canonical_from_jats(SAMPLE_JATS_XML, Some(&expected)).unwrap();
    assert_eq!(canonical.schema, CANONICAL_FULLTEXT_SCHEMA);
    assert_eq!(canonical.doi.as_deref(), Some("10.1002/adhm.201400760"));
    assert_eq!(canonical.sections.len(), 2);

    let md = render_markdown(&canonical);
    assert!(md.contains("Biomimetic Scaffold for Rotator Cuff Tendon Regeneration"));
    assert!(md.contains("10.1002/adhm.201400760"));
    assert!(md.contains("load-to-failure increased"));

    let pdf_bytes = synthesize_pdf_from_canonical(&canonical).unwrap();
    assert!(pdf_bytes.starts_with(b"%PDF-"));
    let v = verify::verify_pdf_bytes(&pdf_bytes, &expected);
    assert!(
        v.ok,
        "synthesized JATS PDF must pass strict verify_pdf_bytes: {v:?}"
    );
}

#[test]
fn html_fulltext_converts_to_canonical_markdown_and_verified_pdf() {
    let expected = PaperRef {
        doi: Some("10.1302/0301-620x.91b12.22370".into()),
        title: Some("Bone and Joint Arthroscopic Repair Outcomes".into()),
        year: Some(2023),
        ..Default::default()
    };
    let canonical = extract_canonical_from_html(SAMPLE_HTML, Some(&expected)).unwrap();
    assert_eq!(
        canonical.doi.as_deref(),
        Some("10.1302/0301-620x.91b12.22370")
    );
    assert!(!canonical.sections.is_empty());

    let temp = TempDir::new().unwrap();
    let html_path = temp.path().join("bj.html");
    std::fs::write(&html_path, SAMPLE_HTML).unwrap();

    let ensured = ensure_pdf(
        &html_path,
        Format::Html,
        Some(&expected),
        None,
        &EnsurePdfOptions::default(),
    )
    .unwrap();
    assert!(ensured.pdf_path.is_file());
    assert_eq!(ensured.origin, PdfOrigin::SynthesizedFromHtml);
    assert_eq!(ensured.engine, PdfSynthEngine::LopdfPureRust);
    assert!(
        ensured.verification.ok,
        "synthesized HTML PDF must pass strict verification: {:?}",
        ensured.verification
    );
}

#[test]
fn paperforge_export_bundle_handles_jats_html_and_skipped_items() {
    let temp = TempDir::new().unwrap();
    let out_dir = temp.path().join("out");
    std::fs::create_dir_all(&out_dir).unwrap();

    let xml_path = out_dir.join("10.1002_adhm.201400760.xml");
    std::fs::write(&xml_path, SAMPLE_JATS_XML).unwrap();
    // Add a sibling supplementary file to verify SI discovery
    let si_path = out_dir.join("10.1002_adhm.201400760_SI.csv");
    std::fs::write(&si_path, "sample,value\n1,42\n").unwrap();

    let html_path = out_dir.join("10.1302_0301-620x.91b12.22370.html");
    std::fs::write(&html_path, SAMPLE_HTML).unwrap();

    let mut r_xml = PaperResult::new(&PaperRef::parse_input("10.1002/adhm.201400760").unwrap());
    r_xml.status = OutcomeStatus::FetchedOa;
    r_xml.source = Some(ProviderId::NcbiPmc);
    r_xml.artifact = Some(Artifact {
        path: xml_path,
        sha256: "dummy".into(),
        bytes: SAMPLE_JATS_XML.len() as u64,
        format: Format::JatsXml,
        version: None,
        source: ProviderId::NcbiPmc,
        verification: Verification {
            ok: true,
            reason: "verified JATS XML".into(),
            pages: 0,
            title_match: Some(true),
            has_text: true,
        },
    });

    let mut r_html =
        PaperResult::new(&PaperRef::parse_input("10.1302/0301-620x.91b12.22370").unwrap());
    r_html.status = OutcomeStatus::FetchedInstitution;
    r_html.source = Some(ProviderId::Institution);
    r_html.artifact = Some(Artifact {
        path: html_path,
        sha256: "dummy".into(),
        bytes: SAMPLE_HTML.len() as u64,
        format: Format::Html,
        version: None,
        source: ProviderId::Institution,
        verification: Verification {
            ok: true,
            reason: "verified HTML".into(),
            pages: 0,
            title_match: Some(true),
            has_text: true,
        },
    });

    let mut r_ne = PaperResult::new(&PaperRef::parse_input("10.1016/j.ne").unwrap());
    r_ne.status = OutcomeStatus::NotEntitled;
    r_ne.message = Some("no subscription".into());

    // Adapt single result
    let adapted = adapt_result_for_paperforge(&r_xml, None, true).unwrap();
    assert!(adapted.paperforge_ready);
    assert!(adapted
        .synthesized_pdf_path
        .as_ref()
        .is_some_and(|p| p.is_file()));
    assert!(adapted
        .canonical_json_path
        .as_ref()
        .is_some_and(|p| p.is_file()));
    assert!(adapted
        .fulltext_md_path
        .as_ref()
        .is_some_and(|p| p.is_file()));
    assert!(
        !adapted.si_paths.is_empty(),
        "sibling SI file must be discovered"
    );

    // Export full bundle
    let bundle_dir = temp.path().join("paperforge-bundle");
    let bundle = export_for_paperforge(&[r_xml, r_html, r_ne], &bundle_dir).unwrap();
    assert_eq!(bundle.schema, EXPORT_BUNDLE_SCHEMA);
    assert!(bundle.manifest_path.is_file());
    assert_eq!(bundle.count, 2);
    assert_eq!(bundle.ready_count, 2);
    assert_eq!(bundle.synthesized_pdf_count, 2);
    assert_eq!(bundle.skipped.len(), 1);
    assert_eq!(bundle.skipped[0].status, "NOT_ENTITLED");

    for item in &bundle.items {
        assert!(item.paperforge_ready);
        assert!(item.ocr_bypass_recommended);
        assert!(item.pdf_path.is_file());
        assert!(item.zotero_attach_path.is_file());
        assert!(item
            .canonical_json_path
            .as_ref()
            .is_some_and(|p| p.is_file()));
        assert!(item.fulltext_md_path.as_ref().is_some_and(|p| p.is_file()));
        assert!(item
            .blocks_raw_jsonl_path
            .as_ref()
            .is_some_and(|p| p.is_file()));
    }
}

#[tokio::test]
async fn zotero_original_format_mime_clipper_roundtrip_and_live_journal_pdf() {
    use paperforge_fetch::format_adapter::{
        extract_canonical_from_html_with_url, parse_clipper_markdown, render_clipper_markdown,
        render_journal_pdf_bytes,
    };
    use paperforge_fetch::zotero::{
        attachment_item_payload, infer_attachment_content_type,
        journal_article_payload_from_canonical,
    };

    // 1. Original-format Zotero MIME inference, attachment payload & uppercase "DOI"
    assert_eq!(
        infer_attachment_content_type("paper.pdf"),
        "application/pdf"
    );
    assert_eq!(infer_attachment_content_type("paper.html"), "text/html");
    assert_eq!(
        infer_attachment_content_type("paper.xml"),
        "application/xml"
    );
    assert_eq!(infer_attachment_content_type("paper.md"), "text/markdown");

    let sparse_ref = PaperRef::parse_input("10.1016/j.sparse.001").unwrap();
    let sparse_zotero = journal_article_payload_from_canonical(&sparse_ref, None);
    assert_eq!(sparse_zotero["DOI"], "10.1016/j.sparse.001");
    assert!(sparse_zotero.get("doi").is_none());
    assert!(sparse_zotero.get("creators").is_none());
    assert!(sparse_zotero.get("publicationTitle").is_none());

    let xml_payload = attachment_item_payload("ITEM123", "10.1002_adhm.xml", None);
    assert_eq!(xml_payload["contentType"], "application/xml");
    let html_payload = attachment_item_payload("ITEM123", "10.1302_bj.html", None);
    assert_eq!(html_payload["contentType"], "text/html");

    // 2. Publisher DOM (ScienceDirect-style) + JSON-LD + Clipper YAML-Markdown symmetric roundtrip
    let sd_html = br#"<!doctype html>
<html>
<head>
  <script type="application/ld+json">
  {
    "@type": "ScholarlyArticle",
    "headline": "ScienceDirect Clipper Template Study",
    "author": [{"name": "Alice Smith"}, {"name": "Wei Wang"}],
    "datePublished": "2025-02-01",
    "isPartOf": {"name": "Journal of Biomechanics"}
  }
  </script>
  <meta name="citation_doi" content="10.1016/j.jbiomech.2025.001">
</head>
<body>
  <nav>Navigation noise must be stripped</nav>
  <article>
    <div id="abstracts"><p>Structured Clipper abstract for rotator cuff biomechanics.</p></div>
    <div id="body">
      <section><h2>Introduction</h2><p>Shoulder tendon healing relies on collagen alignment and cyclic loading control.</p></section>
      <section><h2>Discussion</h2><p>Clipper symmetric roundtrip preserves headings, DOI, authors, and paragraphs.</p></section>
    </div>
  </article>
  <footer>Copyright Elsevier</footer>
</body>
</html>"#;

    let expected = PaperRef {
        doi: Some("10.1016/j.jbiomech.2025.001".into()),
        title: Some("ScienceDirect Clipper Template Study".into()),
        year: Some(2025),
        ..Default::default()
    };
    let canonical = extract_canonical_from_html_with_url(
        sd_html,
        Some(&expected),
        Some("https://www.sciencedirect.com/science/article/pii/S002192902500001X"),
    )
    .unwrap();
    assert_eq!(
        canonical.doi.as_deref(),
        Some("10.1016/j.jbiomech.2025.001")
    );
    assert_eq!(
        canonical.journal.as_deref(),
        Some("Journal of Biomechanics")
    );

    let rich_zotero = journal_article_payload_from_canonical(&expected, Some(&canonical));
    assert_eq!(rich_zotero["DOI"], "10.1016/j.jbiomech.2025.001");
    assert_eq!(rich_zotero["publicationTitle"], "Journal of Biomechanics");
    assert!(rich_zotero["creators"]
        .as_array()
        .is_some_and(|c| c.len() == 2));

    let clipper_md = render_clipper_markdown(
        &canonical,
        Some("https://www.sciencedirect.com/science/article/pii/S002192902500001X"),
    );
    assert!(clipper_md.starts_with("---\n"));
    assert!(clipper_md.contains("10.1016/j.jbiomech.2025.001"));

    let reparsed = parse_clipper_markdown(&clipper_md, Some(&expected)).unwrap();
    assert_eq!(reparsed.doi.as_deref(), Some("10.1016/j.jbiomech.2025.001"));
    assert_eq!(reparsed.title, canonical.title);
    assert!(!reparsed.sections.is_empty());

    // 3. Live in-memory Journal PDF synthesis passes strict verify_pdf_bytes
    let rendered = render_journal_pdf_bytes(&reparsed, None).await.unwrap();
    assert!(rendered.bytes.starts_with(b"%PDF-"));
    assert!(
        rendered.verification.ok,
        "live Journal PDF must pass verify_pdf_bytes: {:?}",
        rendered.verification
    );
    let v2 = verify::verify_pdf_bytes(&rendered.bytes, &expected);
    assert!(v2.ok, "verify_pdf_bytes mismatch: {v2:?}");
}

#[tokio::test]
async fn tier_a_no_double_footer_tier_b_full_pmcid_and_bone_and_joint_paywall_rejected() {
    use paperforge_fetch::format_adapter::{
        extract_canonical_from_html_with_url, extract_canonical_from_jats,
        render_journal_pdf_bytes, render_printable_html,
    };

    // 1. Tier A printable HTML must not emit CSS @page margin-box footers that collide with CDP footerTemplate
    let expected_jats = PaperRef {
        doi: Some("10.1002/adhm.201400760".into()),
        pmcid: Some("PMC4507442".into()),
        title: Some("Biomaterials for Bone Regenerative Engineering".into()),
        ..Default::default()
    };
    let sample_jats = br#"<article xmlns:mml="http://www.w3.org/1998/Math/MathML">
      <front><article-meta>
        <article-id pub-id-type="doi">10.1002/adhm.201400760</article-id>
        <article-id pub-id-type="pmc">PMC4507442</article-id>
        <title-group><article-title>Biomaterials for Bone Regenerative Engineering</article-title></title-group>
        <abstract><p>Regenerative engineering overview for bone tissue repair.</p></abstract>
      </article-meta></front>
      <body>
        <sec><title>Introduction</title><p>Bone defects require osteoconductive scaffolds.</p></sec>
        <sec><title>Discussion</title><p>Biomaterials support clinical translation.</p></sec>
      </body>
    </article>"#;
    let canonical = extract_canonical_from_jats(sample_jats, Some(&expected_jats)).unwrap();
    let print_html = render_printable_html(&canonical);
    assert!(
        !print_html.contains("@bottom-left") && !print_html.contains("@bottom-right"),
        "CSS @page bottom boxes must be absent so CDP footerTemplate does not double-render"
    );

    // 2. Tier B lopdf footer must retain the complete PMCID (PMC4507442), not truncate to PMC4
    let rendered = render_journal_pdf_bytes(&canonical, None).await.unwrap();
    assert!(
        rendered.verification.ok,
        "verify failed: {:?}",
        rendered.verification
    );
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tmp.path(), &rendered.bytes).unwrap();
    let extracted_text = pdf_extract::extract_text(tmp.path()).unwrap();
    assert!(
        extracted_text.contains("PMC4507442"),
        "Tier B PDF footer/text must preserve full PMC4507442, got: {extracted_text}"
    );

    // 3. Bone & Joint abstract + nav ("Research methods course") + "Purchase the article" paywall HTML must be rejected
    let bj_paywall_html = format!(
        r#"<!doctype html><html><head><title>Comparative anatomy of the rotator cuff</title></head><body>
        <nav class="navbar">Archive Browser<ul><li>Podcasts</li><li>Research methods course</li></ul></nav>
        <article>
          <h1>Comparative anatomy of the rotator cuff</h1>
          <div class="abstractSection"><p>We dissected the shoulders of 23 different species and compared tendons. {}</p></div>
          <div class="purchase"><h2>Purchase options</h2><h3>Purchase the article</h3><p>Access this article for 72 hours. GBP 30.00</p></div>
        </article>
        </body></html>"#,
        "Abstract anatomical comparison sentence. ".repeat(40)
    );
    let bj_ref = PaperRef {
        doi: Some("10.1302/0301-620x.91b12.22370".into()),
        title: Some("Comparative anatomy of the rotator cuff".into()),
        ..Default::default()
    };
    let v_bj = verify::verify_html_bytes(bj_paywall_html.as_bytes(), &bj_ref);
    assert!(
        !v_bj.ok,
        "Bone & Joint paywall + nav HTML must be rejected, got: {v_bj:?}"
    );
    let extracted_bj = extract_canonical_from_html_with_url(
        bj_paywall_html.as_bytes(),
        Some(&bj_ref),
        Some("https://boneandjoint.org.uk/article/10.1302/0301-620X.91B12.22370/pdf"),
    );
    assert!(
        extracted_bj.is_err(),
        "extract_canonical_from_html_with_url must reject paywall boilerplate HTML"
    );
}
