use paperforge_fetch::config::Config;
use paperforge_fetch::institution::{
    builtin_school_presets, carsi_wayfless_url, load_school_presets, search_school_presets,
    search_school_presets_with_dir, InstitutionClient, InstitutionMode, SchoolPreset, WebVpnKind,
    DEFAULT_WEBVPN_BASE,
};
use std::collections::HashSet;
use tempfile::TempDir;

#[test]
fn embedded_catalog_integrity_and_legal_boundaries() {
    let presets = builtin_school_presets();
    assert!(
        presets.len() >= 100,
        "expected >= 100 embedded presets, got {}",
        presets.len()
    );
    let verified_count = presets.iter().filter(|p| p.verified).count();
    assert!(
        verified_count >= 100,
        "expected >= 100 verified real university presets, got {verified_count}"
    );

    let mut seen_ids = HashSet::new();
    let forbidden_tokens = [
        "sci-hub",
        "scihub",
        "libgen",
        "annas-archive",
        "z-lib",
        ".onion",
        "proxy_pool",
    ];

    for p in presets {
        assert!(!p.id.trim().is_empty(), "preset id must be non-empty");
        assert!(
            !p.name.trim().is_empty(),
            "preset {} name must be non-empty",
            p.id
        );
        let id_lower = p.id.to_ascii_lowercase();
        assert!(
            seen_ids.insert(id_lower.clone()),
            "duplicate preset id detected: {}",
            p.id
        );

        // Validate HTTPS base URL with host and no trailing slash.
        assert!(
            !p.webvpn_base.ends_with('/'),
            "preset {} webvpn_base must not have trailing slash: {}",
            p.id,
            p.webvpn_base
        );
        let parsed = url::Url::parse(&p.webvpn_base).unwrap_or_else(|e| {
            panic!(
                "preset {} has invalid webvpn_base {}: {e}",
                p.id, p.webvpn_base
            )
        });
        assert_eq!(
            parsed.scheme(),
            "https",
            "preset {} webvpn_base must use https: {}",
            p.id,
            p.webvpn_base
        );
        let host = parsed
            .host_str()
            .unwrap_or_else(|| panic!("preset {} webvpn_base missing host", p.id))
            .to_ascii_lowercase();

        // Never treat aTrust portal vpn.zju.edu.cn as WRD WebVPN.
        if p.kind == WebVpnKind::Wrd {
            assert_ne!(
                host, "vpn.zju.edu.cn",
                "preset {} must not use aTrust portal vpn.zju.edu.cn as WRD",
                p.id
            );
        }

        // Strict legal boundary check: no shadow libraries or piracy mirrors.
        let haystack = format!(
            "{} {} {} {:?} {:?}",
            p.id, p.name, p.webvpn_base, p.template, p.carsi_idp
        )
        .to_ascii_lowercase();
        for bad in &forbidden_tokens {
            assert!(
                !haystack.contains(bad),
                "preset {} violated legal boundary token {bad}",
                p.id
            );
        }

        // Validate custom AES-128-CFB WRD key/IV lengths when present.
        if let Some(key) = &p.rewrite_key {
            assert_eq!(
                key.len(),
                16,
                "preset {} rewrite_key must be 16 bytes, got {}",
                p.id,
                key.len()
            );
        }
        if let Some(iv) = &p.rewrite_iv {
            assert_eq!(
                iv.len(),
                16,
                "preset {} rewrite_iv must be 16 bytes, got {}",
                p.id,
                iv.len()
            );
        }

        // CARSI presets must provide an HTTPS IdP entityID.
        if p.kind == WebVpnKind::Carsi {
            let idp = p
                .carsi_idp
                .as_deref()
                .unwrap_or_else(|| panic!("CARSI preset {} missing carsi_idp", p.id));
            let idp_url = url::Url::parse(idp)
                .unwrap_or_else(|e| panic!("CARSI preset {} invalid carsi_idp {idp}: {e}", p.id));
            assert_eq!(idp_url.scheme(), "https");
        }

        // Templated presets must include a valid placeholder.
        if let Some(tmpl) = &p.template {
            assert!(
                tmpl.contains("{url}")
                    || tmpl.contains("{url_encoded}")
                    || tmpl.contains("{host_dashed}"),
                "preset {} template missing placeholder: {tmpl}",
                p.id
            );
        }
    }

    // Legacy preset IDs must remain backward-compatible.
    for legacy_id in [
        "zju",
        "zju-carsi",
        "thu-wrd",
        "pku-carsi",
        "sjtu-wrd",
        "ezproxy-login",
        "ezproxy-dashed",
    ] {
        assert!(
            seen_ids.contains(legacy_id),
            "missing backward-compatible legacy preset id: {legacy_id}"
        );
    }

    // All major gateway kinds must be represented.
    let kinds: HashSet<WebVpnKind> = presets.iter().map(|p| p.kind).collect();
    assert!(kinds.contains(&WebVpnKind::Wrd));
    assert!(kinds.contains(&WebVpnKind::Carsi));
    assert!(kinds.contains(&WebVpnKind::EzProxy));
    assert!(kinds.contains(&WebVpnKind::Shibboleth));
}

#[test]
fn school_preset_serde_backward_compatibility() {
    let legacy_json = r#"{
        "id": "legacy-u",
        "name": "Legacy University",
        "kind": "wrd",
        "webvpn_base": "https://webvpn.legacy.edu"
    }"#;
    let parsed: SchoolPreset = serde_json::from_str(legacy_json).expect("legacy JSON parses");
    assert_eq!(parsed.id, "legacy-u");
    assert_eq!(parsed.kind, WebVpnKind::Wrd);
    assert!(parsed.chinese_name.is_none());
    assert!(parsed.aliases.is_empty());
    assert!(!parsed.verified);

    // Optional empty/default fields should be omitted on serialization.
    let serialized = serde_json::to_string(&parsed).expect("serialize");
    assert!(!serialized.contains("chinese_name"));
    assert!(!serialized.contains("aliases"));
    assert!(!serialized.contains("verified"));
}

#[test]
fn bilingual_search_chinese_pinyin_english_domain_and_kind() {
    // Chinese short names should rank the exact university first (not substring collisions like 西北大学 for 北大).
    let expected_top = [
        ("浙大", "zju"),
        ("浙江大学", "zju"),
        ("北大", "pku-wrd"),
        ("北京大学", "pku-wrd"),
        ("清华", "thu-wrd"),
        ("清华大学", "thu-wrd"),
        ("复旦", "fdu-wrd"),
        ("复旦大学", "fdu-wrd"),
        ("上交", "sjtu-wrd"),
        ("协和", "pumc-wrd"),
        ("中山", "sysu-carsi"),
        ("南大", "nju-carsi"),
        ("武大", "whu-carsi"),
        ("华科", "hust-carsi"),
        ("川大", "scu-wrd"),
        ("哈工大", "hit-carsi"),
        ("中科大", "ustc-wrd"),
        ("国科大", "ucas-wrd"),
        ("港大", "hku-ezproxy"),
        ("港科大", "hkust-ezproxy"),
        ("哈佛", "harvard-openathens"),
        ("牛津", "oxford-ezproxy"),
    ];
    for (query, expected_id) in expected_top {
        let hits = search_school_presets(Some(query));
        assert!(
            !hits.is_empty(),
            "expected hits for Chinese query `{query}`"
        );
        assert_eq!(
            hits[0].id, expected_id,
            "query `{query}` ranked `{}` first instead of `{expected_id}`",
            hits[0].id
        );
    }

    // Pinyin / English abbreviations
    for (query, expected_id) in [
        ("zju", "zju"),
        ("ZJU", "zju"),
        ("pku", "pku-wrd"),
        ("thu", "thu-wrd"),
        ("fdu", "fdu-wrd"),
        ("sjtu", "sjtu-wrd"),
        ("pumc", "pumc-wrd"),
        ("sysu", "sysu-carsi"),
        ("mit", "mit-ezproxy"),
        ("oxford", "oxford-ezproxy"),
        ("harvard", "harvard-openathens"),
        ("nus", "nus-ezproxy"),
        ("hku", "hku-ezproxy"),
        ("hkust", "hkust-ezproxy"),
    ] {
        let hits = search_school_presets(Some(query));
        assert!(!hits.is_empty(), "expected hits for abbr `{query}`");
        assert_eq!(
            hits[0].id, expected_id,
            "abbr `{query}` ranked `{}` first instead of `{expected_id}`",
            hits[0].id
        );
    }

    // Domain search
    let domain_hits = search_school_presets(Some("webvpn.tsinghua.edu.cn"));
    assert_eq!(domain_hits.first().map(|p| p.id.as_str()), Some("thu-wrd"));

    let mit_domain = search_school_presets(Some("libproxy.mit.edu"));
    assert_eq!(
        mit_domain.first().map(|p| p.id.as_str()),
        Some("mit-ezproxy")
    );

    // Kind search
    let ez = search_school_presets(Some("ezproxy"));
    assert!(
        ez.len() >= 10,
        "expected >=10 ezproxy presets, got {}",
        ez.len()
    );
    assert!(ez.iter().any(|p| p.id == "ezproxy-login"));
    assert!(ez.iter().any(|p| p.id == "mit-ezproxy"));

    let carsi = search_school_presets(Some("carsi"));
    assert!(
        carsi.len() >= 20,
        "expected >=20 carsi presets, got {}",
        carsi.len()
    );
    assert!(carsi.iter().any(|p| p.id == "pku-carsi"));

    let wrd = search_school_presets(Some("wrd"));
    assert!(
        wrd.len() >= 100,
        "expected >=100 wrd presets, got {}",
        wrd.len()
    );

    // Multi-token search
    let zju_carsi = search_school_presets(Some("浙大 carsi"));
    assert_eq!(zju_carsi.first().map(|p| p.id.as_str()), Some("zju-carsi"));

    // Empty / None query returns full catalog
    assert_eq!(
        search_school_presets(None).len(),
        builtin_school_presets().len()
    );
    assert_eq!(
        search_school_presets(Some("   ")).len(),
        builtin_school_presets().len()
    );
}

#[test]
fn every_catalog_preset_constructs_client_and_rewrites_urls() {
    let temp = TempDir::new().unwrap();
    let sample_url = "https://www.sciencedirect.com/science/article/pii/S1479666X17300884";

    for preset in builtin_school_presets() {
        let mut cfg = Config {
            data_dir: temp.path().join(&preset.id),
            ..Default::default()
        };
        cfg.apply_school_preset(preset);

        let client = InstitutionClient::new(&cfg)
            .unwrap_or_else(|e| panic!("preset {} failed InstitutionClient::new: {e}", preset.id));
        let rewritten = client
            .rewrite_url(sample_url)
            .unwrap_or_else(|e| panic!("preset {} failed rewrite_url: {e}", preset.id));
        assert!(
            rewritten.starts_with("https://"),
            "preset {} produced non-https URL: {rewritten}",
            preset.id
        );
        match preset.kind {
            WebVpnKind::Wrd => {
                assert!(
                    rewritten.starts_with(&format!("{}/https/", preset.webvpn_base)),
                    "WRD preset {} bad rewrite: {rewritten}",
                    preset.id
                );
            }
            WebVpnKind::EzProxy => {
                if preset
                    .template
                    .as_deref()
                    .is_some_and(|t| t.contains("{host_dashed}"))
                {
                    assert!(
                        rewritten.contains("www-sciencedirect-com."),
                        "host_dashed preset {} bad rewrite: {rewritten}",
                        preset.id
                    );
                } else {
                    assert!(
                        rewritten.starts_with(&format!("{}/login?url=", preset.webvpn_base)),
                        "EZproxy preset {} bad rewrite: {rewritten}",
                        preset.id
                    );
                }
            }
            WebVpnKind::Carsi => {
                assert!(
                    rewritten.contains("sciencedirect.com/user/institution/login?"),
                    "CARSI preset {} bad rewrite: {rewritten}",
                    preset.id
                );
                assert!(
                    rewritten.contains("entityID="),
                    "CARSI preset {} missing entityID: {rewritten}",
                    preset.id
                );
            }
            WebVpnKind::Shibboleth | WebVpnKind::Custom => {}
        }
    }

    // Verify custom WRD key + distinct IV (Zhaoqing University) actually uses its custom IV prefix.
    let zqu = search_school_presets(Some("zqu-wrd"))
        .into_iter()
        .next()
        .expect("zqu-wrd preset");
    assert_eq!(zqu.rewrite_key.as_deref(), Some("a#08w3%r8*4GkTcH"));
    assert_eq!(zqu.rewrite_iv.as_deref(), Some("4&0TB20Ujm%mvT.K"));
    let mut cfg = Config {
        data_dir: temp.path().join("zqu-custom"),
        ..Default::default()
    };
    cfg.apply_school_preset(&zqu);
    let client = InstitutionClient::new(&cfg).expect("zqu client");
    let rewritten = client
        .rewrite_url("https://www.nature.com/articles/1")
        .unwrap();
    let expected_iv_hex = hex::encode("4&0TB20Ujm%mvT.K".as_bytes());
    assert!(
        rewritten.starts_with(&format!(
            "https://webvpn.zqu.edu.cn/https/{expected_iv_hex}"
        )),
        "expected custom IV prefix in rewritten URL, got {rewritten}"
    );

    // Verify CARSI WAYFless rewriting across multiple publishers.
    let springer = carsi_wayfless_url(
        "https://link.springer.com/article/10.1007/s00134-020-05991-x",
        "https://idp.pku.edu.cn/idp/shibboleth",
    )
    .unwrap();
    assert!(springer.starts_with("https://wayf.springernature.com/?"));
    assert!(springer.contains("idp=https%3A%2F%2Fidp.pku.edu.cn"));
}

#[test]
fn user_override_schools_json_merges_and_replaces_safely() {
    let temp = TempDir::new().unwrap();
    let override_path = temp.path().join("schools.json");
    let custom_json = r#"[
        {
            "id": "my-hospital",
            "name": "My Teaching Hospital Library (EZproxy)",
            "kind": "ezproxy",
            "webvpn_base": "https://ezproxy.myhospital.org",
            "template": "{base}/login?url={url_encoded}",
            "chinese_name": "我的附属医院",
            "aliases": ["myhosp", "附属医院"],
            "country": "CN",
            "verified": true
        },
        {
            "id": "ZJU",
            "name": "Zhejiang University Custom Mirror",
            "kind": "wrd",
            "webvpn_base": "https://custom-webvpn.zju.edu.cn",
            "url_style": "query",
            "chinese_name": "浙江大学",
            "aliases": ["zju", "浙大"],
            "verified": true
        }
    ]"#;
    std::fs::write(&override_path, custom_json).unwrap();

    // Built-in search without data_dir is unaffected.
    assert!(search_school_presets(Some("my-hospital")).is_empty());
    assert_eq!(
        search_school_presets(Some("zju"))[0].webvpn_base,
        "https://webvpn.zju.edu.cn"
    );

    // Search with data_dir includes the new custom school and replaces `zju` in place without duplicates.
    let merged = load_school_presets(Some(temp.path()));
    assert_eq!(merged.len(), builtin_school_presets().len() + 1);

    let custom_hits = search_school_presets_with_dir(Some("附属医院"), Some(temp.path()));
    assert_eq!(
        custom_hits.first().map(|p| p.id.as_str()),
        Some("my-hospital")
    );

    let zju_hits = search_school_presets_with_dir(Some("zju"), Some(temp.path()));
    assert_eq!(zju_hits[0].webvpn_base, "https://custom-webvpn.zju.edu.cn");
    assert_eq!(zju_hits[0].url_style.as_deref(), Some("query"));

    // Wrapped {"schools": [...]} format also works.
    let wrapped_dir = TempDir::new().unwrap();
    std::fs::write(
        wrapped_dir.path().join("schools.json"),
        r#"{"schools":[{"id":"wrapped-u","name":"Wrapped Univ","kind":"wrd","webvpn_base":"https://webvpn.wrapped.edu"}]}"#,
    )
    .unwrap();
    let wrapped_hits = search_school_presets_with_dir(Some("wrapped-u"), Some(wrapped_dir.path()));
    assert_eq!(wrapped_hits.len(), 1);
    assert_eq!(wrapped_hits[0].id, "wrapped-u");

    // Malformed override JSON degrades gracefully to built-in catalog.
    let bad_dir = TempDir::new().unwrap();
    std::fs::write(bad_dir.path().join("schools.json"), "{ not valid json").unwrap();
    assert_eq!(
        load_school_presets(Some(bad_dir.path())).len(),
        builtin_school_presets().len()
    );
}

#[tokio::test]
async fn zero_zju_hardcode_default_and_explicit_zju_activation() {
    assert!(
        DEFAULT_WEBVPN_BASE.is_empty(),
        "DEFAULT_WEBVPN_BASE must not hardcode ZJU"
    );
    let temp = TempDir::new().unwrap();
    let mut cfg = Config {
        data_dir: temp.path().join("fresh"),
        ..Default::default()
    };
    assert!(
        cfg.webvpn_base.is_empty(),
        "Config::default().webvpn_base must be empty, got {:?}",
        cfg.webvpn_base
    );
    assert!(cfg.school_id.is_none());
    assert!(cfg.school_name.is_none());

    // Unconfigured default client constructs cleanly and stays in Direct mode.
    let client = InstitutionClient::new(&cfg).expect("unconfigured client");
    assert!(!client.is_webvpn_configured());
    assert!(!client.webvpn_ready());
    assert_eq!(client.effective_mode(), InstitutionMode::Direct);
    assert!(client.login_url().is_empty());
    assert!(client.probe_url().is_empty());
    assert!(client
        .rewrite_url("https://www.nature.com/articles/1")
        .is_err());

    let probe = client.probe().await;
    assert!(probe.webvpn_base.is_empty());
    assert!(!probe.reachable);
    assert!(!probe.session_valid);
    assert!(probe
        .message
        .as_deref()
        .is_some_and(|m| m.contains("not configured")));

    // Explicit ZJU activation via preset (`--school zju` path) works seamlessly.
    let zju_preset = search_school_presets(Some("zju"))
        .into_iter()
        .next()
        .expect("zju preset");
    assert_eq!(zju_preset.id, "zju");
    cfg.apply_school_preset(&zju_preset);
    let zju_client = InstitutionClient::new(&cfg).expect("zju client");
    assert!(zju_client.is_webvpn_configured());
    assert_eq!(zju_client.school_id(), "zju");
    assert_eq!(zju_client.webvpn_base(), "https://webvpn.zju.edu.cn");
    let rewritten = zju_client
        .rewrite_url("https://www.nature.com/articles/s41586-020-2649-2")
        .expect("zju rewrite");
    assert!(
        rewritten.starts_with("https://webvpn.zju.edu.cn/https/77726476706e69737468656265737421")
    );

    // Explicit ZJU activation via raw `webvpn_base` (`PAPERFORGE_FETCH_WEBVPN_BASE` path) also works.
    let env_cfg = Config {
        data_dir: temp.path().join("env-zju"),
        webvpn_base: "https://webvpn.zju.edu.cn".into(),
        ..Default::default()
    };
    let env_client = InstitutionClient::new(&env_cfg).expect("env zju client");
    assert_eq!(env_client.school_id(), "zju");
    assert_eq!(env_client.school_name(), "Zhejiang University (ZJU WebVPN)");
    assert!(env_client
        .rewrite_url("https://link.springer.com/article/10.1007/test")
        .unwrap()
        .starts_with("https://webvpn.zju.edu.cn/https/"));
}
