//! Compile bundled JSON metadata and icon tables into sorted static slices so startup pays zero
//! JSON parsing time and zero heap RSS.

use serde_json::Value;
use std::collections::BTreeSet;
use std::env;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=assets/model-metadata.json");
    println!("cargo:rerun-if-changed=assets/model-icons.json");
    let out_dir = env::var("OUT_DIR").expect("OUT_DIR");
    let out = Path::new(&out_dir);
    gen_model_metadata(&out.join("bundled_metadata.rs"));
    gen_model_icons(&out.join("bundled_icons.rs"));
}

fn gen_model_metadata(dest: &Path) {
    let raw = fs::read_to_string("assets/model-metadata.json").expect("read assets/model-metadata.json");
    let data: Value = serde_json::from_str(&raw).expect("parse assets/model-metadata.json");

    let models_obj = data["models"].as_object().expect("models object");
    let mut mod_set = BTreeSet::new();
    for v in models_obj.values() {
        if let Some(arr) = v["input_modalities"].as_array() {
            for m in arr.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()) {
                mod_set.insert(m.to_string());
            }
        }
    }
    let modalities: Vec<String> = mod_set.into_iter().collect();
    assert!(modalities.len() <= 32, "too many modalities for u32 bitmask");

    let mut models: Vec<(&str, u32, u32, u32, u8)> = Vec::with_capacity(models_obj.len());
    for (name, v) in models_obj {
        let cw = v["context_window"].as_u64().filter(|n| (1..=100_000_000).contains(n)).unwrap_or(0) as u32;
        let mo = v["max_output_tokens"].as_u64().filter(|n| (1..=100_000_000).contains(n)).unwrap_or(0) as u32;
        let mut mask = 0u32;
        if let Some(arr) = v["input_modalities"].as_array() {
            if !arr.is_empty() && arr.iter().all(|m| m.as_str().is_some_and(|s| !s.is_empty())) {
                for m in arr.iter().filter_map(Value::as_str) {
                    let idx = modalities.binary_search_by(|x| x.as_str().cmp(m)).expect("modality index");
                    mask |= 1u32 << idx;
                }
            }
        }
        let reasoning = match v["reasoning"].as_bool() {
            None => 0u8,
            Some(false) => 1u8,
            Some(true) => 2u8,
        };
        models.push((name.as_str(), cw, mo, mask, reasoning));
    }
    models.sort_unstable_by(|a, b| a.0.cmp(b.0));

    let efforts_obj = data["efforts"].as_object().expect("efforts object");
    let mut services: Vec<(&str, Vec<(&str, &str)>)> = Vec::with_capacity(efforts_obj.len());
    for (svc, tbl) in efforts_obj {
        let Some(map) = tbl.as_object() else { continue };
        let mut entries: Vec<(&str, &str)> =
            map.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.as_str(), s))).collect();
        entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        services.push((svc.as_str(), entries));
    }
    services.sort_unstable_by(|a, b| a.0.cmp(b.0));

    let mut w = BufWriter::new(File::create(dest).expect("create bundled_metadata.rs"));
    writeln!(w, "pub(crate) const BUNDLED_MODALITIES: &[&str] = &[").unwrap();
    for m in &modalities {
        writeln!(w, "    {m:?},").unwrap();
    }
    writeln!(w, "];").unwrap();
    writeln!(w, "#[derive(Clone, Copy)]").unwrap();
    writeln!(w, "pub(crate) struct BundledModel {{").unwrap();
    writeln!(w, "    pub context_window: u32,").unwrap();
    writeln!(w, "    pub max_output_tokens: u32,").unwrap();
    writeln!(w, "    pub modalities_mask: u32,").unwrap();
    writeln!(w, "    pub reasoning: u8,").unwrap();
    writeln!(w, "}}").unwrap();
    writeln!(w, "pub(crate) static BUNDLED_MODELS: &[(&str, BundledModel)] = &[").unwrap();
    for (name, cw, mo, mask, reasoning) in models {
        writeln!(
            w,
            "    ({name:?}, BundledModel {{ context_window: {cw}, max_output_tokens: {mo}, \
             modalities_mask: {mask}, reasoning: {reasoning} }}),"
        )
        .unwrap();
    }
    writeln!(w, "];").unwrap();
    writeln!(w, "pub(crate) static BUNDLED_EFFORTS: &[(&str, &[(&str, &str)])] = &[").unwrap();
    for (svc, entries) in services {
        writeln!(w, "    ({svc:?}, &[").unwrap();
        for (k, v) in entries {
            writeln!(w, "        ({k:?}, {v:?}),").unwrap();
        }
        writeln!(w, "    ]),").unwrap();
    }
    writeln!(w, "];").unwrap();
    w.flush().unwrap();
}

fn gen_model_icons(dest: &Path) {
    let raw = fs::read_to_string("assets/model-icons.json").expect("read assets/model-icons.json");
    let data: Value = serde_json::from_str(&raw).expect("parse assets/model-icons.json");

    let list = |v: &Value| -> Vec<String> {
        let mut out: Vec<String> =
            v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        out.sort_unstable();
        out.dedup();
        out
    };
    let map = |v: &Value| -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = v
            .as_object()
            .map(|o| o.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string()))).collect())
            .unwrap_or_default();
        out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        out
    };

    let mut w = BufWriter::new(File::create(dest).expect("create bundled_icons.rs"));
    let write_list = |w: &mut BufWriter<File>, name: &str, items: &[String]| {
        writeln!(w, "static {name}: &[&str] = &[").unwrap();
        for s in items {
            writeln!(w, "    {s:?},").unwrap();
        }
        writeln!(w, "];").unwrap();
    };
    let write_map = |w: &mut BufWriter<File>, name: &str, items: &[(String, String)]| {
        writeln!(w, "static {name}: &[(&str, &str)] = &[").unwrap();
        for (k, v) in items {
            writeln!(w, "    ({k:?}, {v:?}),").unwrap();
        }
        writeln!(w, "];").unwrap();
    };

    write_list(&mut w, "ICONS", &list(&data["icons"]));
    write_list(&mut w, "HEADS", &list(&data["heads"]));
    write_map(&mut w, "MODELS", &map(&data["models"]));
    write_map(&mut w, "FAMILIES_MAP", &map(&data["families"]));
    write_map(&mut w, "FAMILY_OF", &map(&data["family_of"]));
    write_map(&mut w, "SVGS", &map(&data["svg"]));
    w.flush().unwrap();
}
