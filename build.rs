use prost::Message;
use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn format_utc_timestamp(epoch_secs: u64) -> String {
    let secs_of_day = epoch_secs % 86400;
    let hours = secs_of_day / 3600;
    let minutes = (secs_of_day % 3600) / 60;
    let seconds = secs_of_day % 60;

    let z = (epoch_secs / 86400) as i64 + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!("{y:04}-{m:02}-{d:02} {hours:02}:{minutes:02}:{seconds:02} UTC")
}

fn snake(name: &str) -> String {
    let mut output = String::new();
    for (index, ch) in name.chars().enumerate() {
        if ch.is_uppercase() && index != 0 {
            output.push('_');
        }
        output.extend(ch.to_lowercase());
    }
    output
}
fn ty(name: &str) -> &str {
    name.rsplit('.').next().unwrap()
}
fn git_is_dirty() -> bool {
    let unstaged = std::process::Command::new("git")
        .args(["diff", "--no-ext-diff", "--quiet"])
        .status()
        .is_ok_and(|s| s.code() == Some(1));
    if unstaged {
        return true;
    }
    std::process::Command::new("git")
        .args(["diff", "--no-ext-diff", "--cached", "--quiet"])
        .status()
        .is_ok_and(|s| s.code() == Some(1))
}

fn resolve_git_head() -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let git_head = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if git_head.is_empty() {
        return None;
    }
    if git_is_dirty() {
        Some(format!("{git_head}-dirty"))
    } else {
        Some(git_head)
    }
}

fn git_path(rel: &str) -> PathBuf {
    if let Ok(output) = std::process::Command::new("git")
        .args(["rev-parse", "--git-path", rel])
        .output()
    {
        if output.status.success() {
            let p = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !p.is_empty() {
                return PathBuf::from(p);
            }
        }
    }
    Path::new(".git").join(rel)
}

fn emit_git_rerun_hints() {
    let head_path = git_path("HEAD");
    if let Ok(head) = fs::read_to_string(&head_path) {
        println!("cargo:rerun-if-changed={}", head_path.display());
        if let Some(ref_path) = head.strip_prefix("ref: ").map(str::trim) {
            let full_ref = git_path(ref_path);
            if full_ref.exists() {
                println!("cargo:rerun-if-changed={}", full_ref.display());
            }
        }
    }
    for rel in ["index", "refs/heads", "packed-refs"] {
        let path = git_path(rel);
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    if let Ok(output) = std::process::Command::new("git")
        .args(["ls-files", "-z"])
        .output()
    {
        if output.status.success() {
            for raw in output.stdout.split(|&b| b == 0) {
                if raw.is_empty() {
                    continue;
                }
                if let Ok(path) = std::str::from_utf8(raw) {
                    if !path.contains(['\n', '\r']) {
                        println!("cargo:rerun-if-changed={path}");
                    }
                }
            }
        }
    }
}

fn canonical_lf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn resolve_build_channel() -> &'static str {
    match env::var("VOLVOXCODE_BUILD_CHANNEL") {
        Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "" | "dev" => "dev",
            "nightly" => "nightly",
            "stable" => "stable",
            other => panic!(
                "invalid VOLVOXCODE_BUILD_CHANNEL {other:?} (expected stable, nightly, or dev)"
            ),
        },
        Err(env::VarError::NotPresent) => "dev",
        Err(env::VarError::NotUnicode(_)) => {
            panic!("VOLVOXCODE_BUILD_CHANNEL must be valid UTF-8 (stable, nightly, or dev)")
        }
    }
}

fn parse_ico(ico: &[u8]) -> (Vec<&[u8]>, Vec<u8>) {
    assert!(ico.len() >= 6, "volvox.ico is truncated");
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let icon_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    assert_eq!(reserved, 0, "volvox.ico reserved header must be 0");
    assert_eq!(icon_type, 1, "volvox.ico must be an ICO resource");
    assert!(count > 0, "volvox.ico must contain at least one icon frame");
    assert!(
        ico.len() >= 6 + count * 16,
        "volvox.ico directory table is truncated"
    );

    let mut frames = Vec::with_capacity(count);
    let mut group_icon = Vec::with_capacity(6 + count * 14);
    group_icon.extend_from_slice(&0u16.to_le_bytes());
    group_icon.extend_from_slice(&1u16.to_le_bytes());
    group_icon.extend_from_slice(&(count as u16).to_le_bytes());

    for i in 0..count {
        let entry = &ico[6 + i * 16..6 + (i + 1) * 16];
        let size = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let end = offset
            .checked_add(size)
            .filter(|&e| size > 0 && e <= ico.len())
            .expect("volvox.ico frame offset/size out of bounds");
        let id = u16::try_from(i + 1).expect("too many icon frames");
        group_icon.extend_from_slice(&entry[..12]);
        group_icon.extend_from_slice(&id.to_le_bytes());
        frames.push(&ico[offset..end]);
    }

    (frames, group_icon)
}

fn push_res_entry(
    out: &mut Vec<u8>,
    type_id: u16,
    name_id: u16,
    mem_flags: u16,
    lang_id: u16,
    data: &[u8],
) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&type_id.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&name_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&mem_flags.to_le_bytes());
    out.extend_from_slice(&lang_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

/// Encodes a standard Win32 `.res` file (accepted directly by MSVC `link.exe` and `lld-link`).
fn encode_win32_res(ico: &[u8]) -> Vec<u8> {
    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;
    const LANG_EN_US: u16 = 0x0409;
    const MEM_MOVEABLE_DISCARDABLE: u16 = 0x1010;
    const MEM_MOVEABLE_PURE_DISCARDABLE: u16 = 0x1030;

    let (frames, group_icon) = parse_ico(ico);
    let mut out = Vec::new();
    push_res_entry(&mut out, 0, 0, 0, 0, &[]);
    for (idx, frame) in frames.iter().enumerate() {
        let id = u16::try_from(idx + 1).expect("too many icon frames");
        push_res_entry(
            &mut out,
            RT_ICON,
            id,
            MEM_MOVEABLE_DISCARDABLE,
            LANG_EN_US,
            frame,
        );
    }
    push_res_entry(
        &mut out,
        RT_GROUP_ICON,
        1,
        MEM_MOVEABLE_PURE_DISCARDABLE,
        LANG_EN_US,
        &group_icon,
    );
    out
}

fn push_rsrc_dir(out: &mut Vec<u8>, id_entries: u16) {
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(&0u32.to_le_bytes()); // TimeDateStamp
    out.extend_from_slice(&0u16.to_le_bytes()); // MajorVersion
    out.extend_from_slice(&0u16.to_le_bytes()); // MinorVersion
    out.extend_from_slice(&0u16.to_le_bytes()); // NumberOfNamedEntries
    out.extend_from_slice(&id_entries.to_le_bytes());
}

fn push_rsrc_dir_entry(out: &mut Vec<u8>, id: u32, offset: u32, is_dir: bool) {
    const SUBDIR_FLAG: u32 = 0x8000_0000;
    out.extend_from_slice(&id.to_le_bytes());
    let target = if is_dir { offset | SUBDIR_FLAG } else { offset };
    out.extend_from_slice(&target.to_le_bytes());
}

/// Encodes a PE/COFF `.rsrc` object (usable directly by GNU `ld` without invoking `windres`).
fn encode_coff_rsrc(ico: &[u8], target_arch: &str) -> Vec<u8> {
    const RT_ICON: u32 = 3;
    const RT_GROUP_ICON: u32 = 14;
    const LANG_EN_US: u32 = 0x0409;
    const IMAGE_FILE_LINE_NUMS_STRIPPED: u16 = 0x0004;
    const IMAGE_SCN_CNT_INITIALIZED_DATA: u32 = 0x0000_0040;
    const IMAGE_SCN_ALIGN_4BYTES: u32 = 0x0030_0000;
    const IMAGE_SCN_MEM_READ: u32 = 0x4000_0000;
    const IMAGE_SYM_CLASS_STATIC: u8 = 3;

    let (machine, reloc_type) = match target_arch {
        "x86_64" => (0x8664u16, 0x0003u16),  // IMAGE_REL_AMD64_ADDR32NB
        "x86" => (0x014cu16, 0x0007u16),     // IMAGE_REL_I386_DIR32NB
        "aarch64" => (0xaa64u16, 0x0002u16), // IMAGE_REL_ARM64_ADDR32NB
        other => panic!("unsupported Windows target architecture for icon embedding: {other}"),
    };

    let (frames, group_icon) = parse_ico(ico);
    let count = frames.len();
    let count_u16 = u16::try_from(count).expect("too many icon frames");

    let rt_icon_dir_off = 32u32;
    let icon_lang_dirs_off = rt_icon_dir_off + 16 + (count as u32) * 8;
    let rt_group_dir_off = icon_lang_dirs_off + (count as u32) * 24;
    let group_lang_dir_off = rt_group_dir_off + 24;
    let data_entries_off = group_lang_dir_off + 24;
    let payloads_off = data_entries_off + ((count + 1) as u32) * 16;

    let mut rsrc = Vec::new();
    // Root directory (RT_ICON, RT_GROUP_ICON)
    push_rsrc_dir(&mut rsrc, 2);
    push_rsrc_dir_entry(&mut rsrc, RT_ICON, rt_icon_dir_off, true);
    push_rsrc_dir_entry(&mut rsrc, RT_GROUP_ICON, rt_group_dir_off, true);

    // RT_ICON ID directory
    push_rsrc_dir(&mut rsrc, count_u16);
    for i in 0..count {
        push_rsrc_dir_entry(
            &mut rsrc,
            (i + 1) as u32,
            icon_lang_dirs_off + (i as u32) * 24,
            true,
        );
    }

    // RT_ICON language directories
    for i in 0..count {
        push_rsrc_dir(&mut rsrc, 1);
        push_rsrc_dir_entry(
            &mut rsrc,
            LANG_EN_US,
            data_entries_off + (i as u32) * 16,
            false,
        );
    }

    // RT_GROUP_ICON ID directory
    push_rsrc_dir(&mut rsrc, 1);
    push_rsrc_dir_entry(&mut rsrc, 1, group_lang_dir_off, true);

    // RT_GROUP_ICON language directory
    push_rsrc_dir(&mut rsrc, 1);
    push_rsrc_dir_entry(
        &mut rsrc,
        LANG_EN_US,
        data_entries_off + (count as u32) * 16,
        false,
    );

    assert_eq!(rsrc.len() as u32, data_entries_off);

    let mut payloads = Vec::new();
    let mut reloc_vas = Vec::with_capacity(count + 1);
    for frame in &frames {
        let entry_va = rsrc.len() as u32;
        let data_off = payloads_off + payloads.len() as u32;
        rsrc.extend_from_slice(&data_off.to_le_bytes());
        rsrc.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        rsrc.extend_from_slice(&0u32.to_le_bytes()); // CodePage
        rsrc.extend_from_slice(&0u32.to_le_bytes()); // Reserved
        reloc_vas.push(entry_va);
        payloads.extend_from_slice(frame);
        while !payloads.len().is_multiple_of(8) {
            payloads.push(0);
        }
    }
    let grp_entry_va = rsrc.len() as u32;
    let grp_data_off = payloads_off + payloads.len() as u32;
    rsrc.extend_from_slice(&grp_data_off.to_le_bytes());
    rsrc.extend_from_slice(&(group_icon.len() as u32).to_le_bytes());
    rsrc.extend_from_slice(&0u32.to_le_bytes());
    rsrc.extend_from_slice(&0u32.to_le_bytes());
    reloc_vas.push(grp_entry_va);
    payloads.extend_from_slice(&group_icon);
    while !payloads.len().is_multiple_of(8) {
        payloads.push(0);
    }

    assert_eq!(rsrc.len() as u32, payloads_off);
    rsrc.extend_from_slice(&payloads);

    let raw_ptr = 20u32 + 40u32;
    let reloc_ptr = raw_ptr + rsrc.len() as u32;
    let sym_ptr = reloc_ptr + (reloc_vas.len() as u32) * 10;

    let mut obj = Vec::with_capacity(sym_ptr as usize + 18 + 4);
    // COFF file header (20 bytes)
    obj.extend_from_slice(&machine.to_le_bytes());
    obj.extend_from_slice(&1u16.to_le_bytes()); // NumberOfSections
    obj.extend_from_slice(&0u32.to_le_bytes()); // TimeDateStamp
    obj.extend_from_slice(&sym_ptr.to_le_bytes()); // PointerToSymbolTable
    obj.extend_from_slice(&1u32.to_le_bytes()); // NumberOfSymbols
    obj.extend_from_slice(&0u16.to_le_bytes()); // SizeOfOptionalHeader
    obj.extend_from_slice(&IMAGE_FILE_LINE_NUMS_STRIPPED.to_le_bytes());

    // Section header: .rsrc (40 bytes)
    obj.extend_from_slice(b".rsrc\0\0\0");
    obj.extend_from_slice(&0u32.to_le_bytes()); // VirtualSize
    obj.extend_from_slice(&0u32.to_le_bytes()); // VirtualAddress
    obj.extend_from_slice(&(rsrc.len() as u32).to_le_bytes());
    obj.extend_from_slice(&raw_ptr.to_le_bytes());
    obj.extend_from_slice(&reloc_ptr.to_le_bytes());
    obj.extend_from_slice(&0u32.to_le_bytes()); // PointerToLinenumbers
    obj.extend_from_slice(&(reloc_vas.len() as u16).to_le_bytes());
    obj.extend_from_slice(&0u16.to_le_bytes()); // NumberOfLinenumbers
    obj.extend_from_slice(
        &(IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_ALIGN_4BYTES | IMAGE_SCN_MEM_READ)
            .to_le_bytes(),
    );

    obj.extend_from_slice(&rsrc);
    for va in reloc_vas {
        obj.extend_from_slice(&va.to_le_bytes());
        obj.extend_from_slice(&0u32.to_le_bytes()); // SymbolTableIndex (.rsrc)
        obj.extend_from_slice(&reloc_type.to_le_bytes());
    }
    // Symbol table entry: .rsrc (18 bytes)
    obj.extend_from_slice(b".rsrc\0\0\0");
    obj.extend_from_slice(&0u32.to_le_bytes()); // Value
    obj.extend_from_slice(&1i16.to_le_bytes()); // SectionNumber (1-based)
    obj.extend_from_slice(&0u16.to_le_bytes()); // Type
    obj.push(IMAGE_SYM_CLASS_STATIC);
    obj.push(0); // NumberOfAuxSymbols

    // Empty COFF string table (4-byte size header)
    obj.extend_from_slice(&4u32.to_le_bytes());
    obj
}

fn embed_windows_icon(out_dir: &Path) {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let icon_path = Path::new("assets/icons/volvox.ico");
    println!("cargo:rerun-if-changed={}", icon_path.display());
    let ico = fs::read(icon_path).expect("read assets/icons/volvox.ico for Windows icon embedding");

    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let res_path = if target_env == "msvc" {
        let p = out_dir.join("volvox.res");
        fs::write(&p, encode_win32_res(&ico)).expect("write Windows .res icon resource");
        p
    } else {
        let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
        let p = out_dir.join("volvox.o");
        fs::write(&p, encode_coff_rsrc(&ico, &target_arch))
            .expect("write Windows COFF .rsrc icon resource");
        p
    };
    println!("cargo:rustc-link-arg-bin=vxc={}", res_path.display());
}

fn main() {
    println!(
        "cargo:rustc-env=VOLVOXCODE_BUILD_TARGET={}",
        env::var("TARGET").expect("Cargo build target")
    );
    println!("cargo:rerun-if-env-changed=VOLVOXCODE_BUILD_CHANNEL");
    println!(
        "cargo:rustc-env=VOLVOXCODE_BUILD_CHANNEL={}",
        resolve_build_channel()
    );
    println!("cargo:rerun-if-env-changed=VOLVOXCODE_BUILD_TIME");
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    if let Some(explicit_time) = env::var("VOLVOXCODE_BUILD_TIME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        println!("cargo:rustc-env=VOLVOXCODE_BUILD_TIME={explicit_time}");
    } else {
        let build_epoch = env::var("SOURCE_DATE_EPOCH")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
            });
        println!("cargo:rustc-env=VOLVOXCODE_BUILD_EPOCH={build_epoch}");
        println!(
            "cargo:rustc-env=VOLVOXCODE_BUILD_TIME={}",
            format_utc_timestamp(build_epoch)
        );
    }

    println!("cargo:rerun-if-env-changed=VOLVOXCODE_GIT_HEAD");
    if let Some(git_head) = env::var("VOLVOXCODE_GIT_HEAD")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != "unknown")
    {
        println!("cargo:rustc-env=VOLVOXCODE_GIT_HEAD={git_head}");
    } else if let Some(git_head) = resolve_git_head() {
        println!("cargo:rustc-env=VOLVOXCODE_GIT_HEAD={git_head}");
    }
    emit_git_rerun_hints();
    let proto_files = [
        "volvox/v1/common.proto",
        "volvox/v1/agent.proto",
        "volvox/v1/channel.proto",
        "volvox/v1/runtime.proto",
    ];
    for rel in &proto_files {
        println!("cargo:rerun-if-changed=proto/{rel}");
    }
    for gen in [
        "common_ffi.rs",
        "agent_ffi.rs",
        "channel_ffi.rs",
        "runtime_ffi.rs",
    ] {
        println!("cargo:rerun-if-changed=src/rpc/generated/{gen}");
    }
    println!("cargo:rerun-if-changed=src/rpc/generated/manifest.json");
    use sha2::{Digest, Sha256};
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read("src/rpc/generated/manifest.json").expect("run make proto first"),
    )
    .unwrap();
    let mut combined_schema = Vec::new();
    for rel in &proto_files {
        let bytes = fs::read(format!("proto/{rel}")).unwrap();
        combined_schema.extend_from_slice(rel.as_bytes());
        combined_schema.push(0);
        combined_schema.extend_from_slice(&canonical_lf(&bytes));
        combined_schema.push(0);
    }
    let schema_hex: String = Sha256::digest(&combined_schema)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        manifest["schema_sha256"].as_str().unwrap(),
        schema_hex,
        "proto changed: run make proto with the pinned Synurang release generator"
    );
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    embed_windows_icon(&output);
    let descriptor = output.join("volvox.v1.bin");
    let full_paths: Vec<String> = proto_files
        .iter()
        .map(|rel| format!("proto/{rel}"))
        .collect();
    tonic_build::configure()
        .protoc_arg("--experimental_allow_proto3_optional")
        .type_attribute(".", "#[derive(serde::Serialize, serde::Deserialize)]")
        .message_attribute(".", "#[serde(default)]")
        .file_descriptor_set_path(&descriptor)
        .compile_protos(&full_paths, &["proto"])
        .expect("generate the volvox.v1 API contract");
    let descriptors =
        prost_types::FileDescriptorSet::decode(fs::read(descriptor).unwrap().as_slice()).unwrap();
    let mut grpc = String::new();
    let mut ffi = String::new();
    let mut flat_clients = String::new();
    let mut ns_structs = String::new();
    let mut ns_accessors = String::new();
    let mut seen_flat: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut unary_method_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for file in &descriptors.file {
        for service in &file.service {
            for method in &service.method {
                if !method.client_streaming.unwrap_or(false)
                    && !method.server_streaming.unwrap_or(false)
                {
                    if let Some(name) = method.name.as_ref() {
                        *unary_method_counts.entry(name.clone()).or_insert(0) += 1;
                    }
                }
            }
        }
    }
    let mut seen_dispatch: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut rpc_req_variants = String::new();
    let mut rpc_resp_variants = String::new();
    let mut rpc_method_paths = String::new();
    let mut rpc_dispatch_arms = String::new();
    for file in descriptors.file {
        let package = file.package.unwrap();
        for service in file.service {
            let name = service.name.unwrap();
            let svc_stem = name.strip_suffix("Service").unwrap_or(&name);
            let ns_name = format!("{name}Client");
            let accessor = snake(svc_stem);
            let mut ns_methods = String::new();
            grpc.push_str(&format!(
                "#[tonic::async_trait]\nimpl pb::{}_server::{} for GrpcApi {{\n",
                snake(&name),
                name
            ));
            ffi.push_str(&format!("impl generated::{}Service for FfiApi {{\n", name));
            for method in service.method {
                let method_name = method.name.unwrap();
                let rust_name = snake(&method_name);
                let request = ty(method.input_type.as_ref().unwrap());
                let response = ty(method.output_type.as_ref().unwrap());
                let path = format!("/{package}.{name}/{method_name}");
                let client_stream = method.client_streaming.unwrap_or(false);
                let server_stream = method.server_streaming.unwrap_or(false);
                assert!(
                    !(client_stream && server_stream),
                    "add bidi-stream codegen before declaring a bidi stream"
                );
                if server_stream {
                    grpc.push_str(&format!("type {method_name}Stream = TypedStream<pb::{response}>;\nasync fn {rust_name}(&self, request: tonic::Request<pb::{request}>) -> std::result::Result<tonic::Response<Self::{method_name}Stream>,tonic::Status> {{ let api = self.for_request(request.extensions()); let principal = api.authorize(request.metadata())?; api.stream(\"{path}\", request.into_inner(), principal).await }}\n"));
                    ffi.push_str(&format!("async fn {rust_name}(&self, context: synurang_call::Context, request: pb::{request}, responses: synurang_call::Sender<pb::{response}>) -> synurang_call::Result<()> {{ self.stream(context,\"{path}\",request,responses).await }}\n"));
                } else if client_stream {
                    grpc.push_str(&format!("async fn {rust_name}(&self, request: tonic::Request<tonic::Streaming<pb::{request}>>) -> std::result::Result<tonic::Response<pb::{response}>,tonic::Status> {{ let api = self.for_request(request.extensions()); let principal = api.authorize(request.metadata())?; api.client_stream(\"{path}\", request.into_inner(), principal).await.map(tonic::Response::new) }}\n"));
                    ffi.push_str(&format!("async fn {rust_name}(&self, context: synurang_call::Context, requests: synurang_call::Receiver<pb::{request}>) -> synurang_call::Result<pb::{response}> {{ self.client_stream(context,\"{path}\",requests).await }}\n"));
                } else {
                    grpc.push_str(&format!("async fn {rust_name}(&self, request: tonic::Request<pb::{request}>) -> std::result::Result<tonic::Response<pb::{response}>,tonic::Status> {{ let api = self.for_request(request.extensions()); let principal = api.authorize(request.metadata())?; api.call(\"{path}\",request.into_inner(), principal).await.map(tonic::Response::new) }}\n"));
                    ffi.push_str(&format!("async fn {rust_name}(&self, context: synurang_call::Context, request: pb::{request}) -> synurang_call::Result<pb::{response}> {{ self.call(context,\"{path}\",request).await }}\n"));
                    ns_methods.push_str(&format!(
                        "pub async fn {rust_name}(&self, request: pb::{request}) -> crate::domain::Result<pb::{response}> {{ self.0.unary(\"{path}\", request).await }}\n"
                    ));
                    if seen_flat.insert(rust_name.clone()) {
                        flat_clients.push_str(&format!(
                            "pub async fn {rust_name}(&self, request: pb::{request}) -> crate::domain::Result<pb::{response}> {{ self.unary(\"{path}\", request).await }}\n"
                        ));
                    }
                    let variant =
                        if unary_method_counts.get(&method_name).copied().unwrap_or(0) == 1 {
                            assert!(
                                seen_dispatch.insert(method_name.clone()),
                                "duplicate unary RPC variant {method_name}"
                            );
                            method_name.clone()
                        } else {
                            let qualified = format!("{svc_stem}{method_name}");
                            assert!(
                                seen_dispatch.insert(qualified.clone()),
                                "duplicate qualified unary RPC variant {qualified}"
                            );
                            qualified
                        };
                    rpc_req_variants.push_str(&format!("    {variant}(pb::{request}),\n"));
                    rpc_resp_variants.push_str(&format!("    {variant}(pb::{response}),\n"));
                    rpc_method_paths
                        .push_str(&format!("            Self::{variant}(_) => \"{path}\",\n"));
                    rpc_dispatch_arms.push_str(&format!(
                        "            RpcRequest::{variant}(req) => Ok(RpcResponse::{variant}(self.unary(\"{path}\", req).await?)),\n"
                    ));
                }
            }
            grpc.push_str("}\n");
            ffi.push_str("}\n");
            if !ns_methods.is_empty() {
                ns_accessors.push_str(&format!(
                    "pub fn {accessor}(&self) -> {ns_name}<'_> {{ {ns_name}(self) }}\n"
                ));
                ns_structs.push_str(&format!(
                    "pub struct {ns_name}<'a>(&'a RpcClient);\nimpl<'a> {ns_name}<'a> {{\n{ns_methods}}}\n"
                ));
            }
        }
    }
    fs::write(output.join("grpc_bindings.rs"), grpc).unwrap();
    fs::write(output.join("ffi_bindings.rs"), ffi).unwrap();
    fs::write(
        output.join("client_bindings.rs"),
        format!("{ns_structs}\nimpl RpcClient {{\n{ns_accessors}{flat_clients}}}\n"),
    )
    .unwrap();
    fs::write(
        output.join("rpc_dispatch.rs"),
        format!(
            "#[allow(clippy::large_enum_variant, dead_code)]\n\
             #[derive(Clone, Debug, PartialEq)]\n\
             pub enum RpcRequest {{\n\
             {rpc_req_variants}}}\n\n\
             #[allow(clippy::large_enum_variant, dead_code)]\n\
             #[derive(Clone, Debug, PartialEq)]\n\
             pub enum RpcResponse {{\n\
             {rpc_resp_variants}}}\n\n\
             impl RpcRequest {{\n\
                 #[allow(dead_code)]\n\
                 pub fn method_path(&self) -> &'static str {{\n\
                     match self {{\n\
             {rpc_method_paths}        }}\n\
                 }}\n\
             }}\n\n\
             impl RpcClient {{\n\
                 pub async fn dispatch(&self, request: RpcRequest) -> crate::domain::Result<RpcResponse> {{\n\
                     match request {{\n\
             {rpc_dispatch_arms}        }}\n\
                 }}\n\
             }}\n"
        ),
    )
    .unwrap();
}
