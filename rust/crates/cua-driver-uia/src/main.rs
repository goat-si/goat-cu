// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

// cua-driver-uia: Windows uiAccess-elevated tool worker.
//
// Listens on \\.\pipe\cua-driver-uia for line-delimited JSON requests with the
// same shape as cua-driver's daemon pipe (\\.\pipe\cua-driver). This is a
// daemon-internal privilege boundary: public CLI/MCP clients must enter through
// the canonical daemon authorization path and cannot call this worker directly.
//
// Protocol (one JSON object per line, both directions):
//   request : {"method":"call","name":"<tool>","args":{...}}
//             {"method":"list"}
//             {"method":"describe","name":"<tool>"}
//             {"method":"shutdown"}
//   response: {"ok":true,"result":...}
//             {"ok":false,"error":"...","exit_code":N}
//
// The protocol is intentionally byte-identical to cua-driver/serve.rs for a
// future authorized parent-daemon forwarding path. No public client route is
// exposed while that forwarding path is unavailable.

#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("cua-driver-uia: Windows-only. (this binary is a no-op on non-Windows hosts.)");
    std::process::exit(0);
}

#[cfg(target_os = "windows")]
use serde::{Deserialize, Serialize};

#[cfg(target_os = "windows")]
#[derive(Debug, Deserialize)]
struct PipeRequest {
    method: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    args: Option<serde_json::Value>,
}

#[cfg(target_os = "windows")]
#[derive(Debug, Serialize)]
struct PipeResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
}

#[cfg(target_os = "windows")]
impl PipeResponse {
    fn ok(result: serde_json::Value) -> Self {
        Self {
            ok: true,
            result: Some(result),
            error: None,
            exit_code: None,
        }
    }
    fn err(msg: impl Into<String>, code: i32) -> Self {
        Self {
            ok: false,
            result: None,
            error: Some(msg.into()),
            exit_code: Some(code),
        }
    }
}

#[cfg(target_os = "windows")]
fn pipe_path() -> &'static str {
    let is_local = std::env::current_exe()
        .ok()
        .and_then(|path| path.file_name().map(|name| name.to_owned()))
        .and_then(|name| name.to_str().map(str::to_owned))
        .is_some_and(|name| name.eq_ignore_ascii_case("cua-driver-uia-local.exe"));
    if is_local {
        r"\\.\pipe\cua-driver-local-uia"
    } else {
        r"\\.\pipe\cua-driver-uia"
    }
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct SecurityAttributesRaw {
    n_length: u32,
    lp_security_descriptor: *mut std::ffi::c_void,
    b_inherit_handle: i32,
}

#[cfg(target_os = "windows")]
unsafe fn security_attrs_from_sddl(
    sddl: &str,
) -> Option<(SecurityAttributesRaw, *mut std::ffi::c_void)> {
    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_security_descriptor: *const u16,
            string_sd_revision: u32,
            security_descriptor: *mut *mut std::ffi::c_void,
            security_descriptor_size: *mut u32,
        ) -> i32;
    }

    let sddl: Vec<u16> = format!("{sddl}\0").encode_utf16().collect();
    let mut descriptor = std::ptr::null_mut();
    let mut descriptor_size = 0_u32;
    let ok = ConvertStringSecurityDescriptorToSecurityDescriptorW(
        sddl.as_ptr(),
        1,
        &mut descriptor,
        &mut descriptor_size,
    );
    if ok == 0 || descriptor.is_null() {
        return None;
    }
    Some((
        SecurityAttributesRaw {
            n_length: std::mem::size_of::<SecurityAttributesRaw>() as u32,
            lp_security_descriptor: descriptor,
            b_inherit_handle: 0,
        },
        descriptor,
    ))
}

/// Read a token's user SID as a string. Borrows `token`; the caller closes it.
#[cfg(target_os = "windows")]
unsafe fn token_user_sid(token: *mut std::ffi::c_void) -> Option<String> {
    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut std::ffi::c_void,
        attributes: u32,
    }
    #[repr(C)]
    struct TokenUserRaw {
        user: SidAndAttributes,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(memory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }
    #[link(name = "advapi32")]
    extern "system" {
        fn GetTokenInformation(
            token: *mut std::ffi::c_void,
            information_class: u32,
            information: *mut std::ffi::c_void,
            information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn ConvertSidToStringSidW(sid: *mut std::ffi::c_void, string_sid: *mut *mut u16) -> i32;
    }

    const TOKEN_USER_CLASS: u32 = 1;
    let mut required = 0_u32;
    let _ = GetTokenInformation(
        token,
        TOKEN_USER_CLASS,
        std::ptr::null_mut(),
        0,
        &mut required,
    );
    if required == 0 {
        return None;
    }
    let mut buffer = vec![0_u8; required as usize];
    let ok = GetTokenInformation(
        token,
        TOKEN_USER_CLASS,
        buffer.as_mut_ptr().cast(),
        required,
        &mut required,
    );
    if ok == 0 {
        return None;
    }
    let token_user = std::ptr::read_unaligned(buffer.as_ptr().cast::<TokenUserRaw>());
    let mut string_sid = std::ptr::null_mut();
    if ConvertSidToStringSidW(token_user.user.sid, &mut string_sid) == 0 || string_sid.is_null() {
        return None;
    }
    let length = (0..)
        .find(|&index| *string_sid.add(index) == 0)
        .unwrap_or(0);
    let sid = String::from_utf16_lossy(std::slice::from_raw_parts(string_sid, length));
    let _ = LocalFree(string_sid.cast());
    (!sid.is_empty()).then_some(sid)
}

#[cfg(target_os = "windows")]
unsafe fn current_user_sid_string() -> Option<String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(
            process: *mut std::ffi::c_void,
            desired_access: u32,
            token: *mut *mut std::ffi::c_void,
        ) -> i32;
    }

    const TOKEN_QUERY: u32 = 0x0008;
    let mut token = std::ptr::null_mut();
    if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 || token.is_null() {
        return None;
    }
    let sid = token_user_sid(token);
    let _ = CloseHandle(token);
    sid
}

/// Read a token's mandatory integrity RID. Borrows `token`.
#[cfg(target_os = "windows")]
unsafe fn token_integrity_rid(token: *mut std::ffi::c_void) -> Option<u32> {
    #[repr(C)]
    struct SidAndAttributes {
        sid: *mut std::ffi::c_void,
        attributes: u32,
    }
    #[repr(C)]
    struct TokenMandatoryLabel {
        label: SidAndAttributes,
    }
    #[link(name = "advapi32")]
    extern "system" {
        fn GetTokenInformation(
            token: *mut std::ffi::c_void,
            information_class: u32,
            information: *mut std::ffi::c_void,
            information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn IsValidSid(sid: *mut std::ffi::c_void) -> i32;
        fn GetSidSubAuthorityCount(sid: *mut std::ffi::c_void) -> *mut u8;
        fn GetSidSubAuthority(sid: *mut std::ffi::c_void, index: u32) -> *mut u32;
    }

    const TOKEN_INTEGRITY_LEVEL_CLASS: u32 = 25;
    let mut required = 0_u32;
    let _ = GetTokenInformation(
        token,
        TOKEN_INTEGRITY_LEVEL_CLASS,
        std::ptr::null_mut(),
        0,
        &mut required,
    );
    if (required as usize) < std::mem::size_of::<TokenMandatoryLabel>() {
        return None;
    }
    // usize storage keeps the SID pointer inside the buffer aligned.
    let mut buffer = vec![0_usize; (required as usize).div_ceil(std::mem::size_of::<usize>())];
    if GetTokenInformation(
        token,
        TOKEN_INTEGRITY_LEVEL_CLASS,
        buffer.as_mut_ptr().cast(),
        required,
        &mut required,
    ) == 0
    {
        return None;
    }
    let label = &*buffer.as_ptr().cast::<TokenMandatoryLabel>();
    let sid = label.label.sid;
    if sid.is_null() || IsValidSid(sid) == 0 {
        return None;
    }
    let count = *GetSidSubAuthorityCount(sid);
    if count == 0 {
        return None;
    }
    Some(*GetSidSubAuthority(sid, u32::from(count) - 1))
}

/// Identify the process behind `process` (opened with at least
/// `PROCESS_QUERY_LIMITED_INFORMATION`). Borrows the handle.
#[cfg(target_os = "windows")]
unsafe fn process_proof(
    process: *mut std::ffi::c_void,
    pid: u32,
) -> Option<cua_driver_uia::AuthorizedParentProof> {
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetProcessTimes(
            process: *mut std::ffi::c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        fn QueryFullProcessImageNameW(
            process: *mut std::ffi::c_void,
            flags: u32,
            name: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(
            process: *mut std::ffi::c_void,
            desired_access: u32,
            token: *mut *mut std::ffi::c_void,
        ) -> i32;
    }

    const TOKEN_QUERY: u32 = 0x0008;
    let (mut creation, mut exit, mut kernel, mut user) = Default::default();
    if GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) == 0 {
        return None;
    }
    let creation_time = (u64::from(creation.high) << 32) | u64::from(creation.low);
    if creation_time == 0 {
        return None;
    }

    let mut path = vec![0_u16; 32_768];
    let mut length = path.len() as u32;
    if QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut length) == 0 || length == 0 {
        return None;
    }
    let image_path = String::from_utf16(&path[..length as usize]).ok()?;

    let mut token = std::ptr::null_mut();
    if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 || token.is_null() {
        return None;
    }
    let user_sid = token_user_sid(token);
    let integrity_rid = token_integrity_rid(token);
    let _ = CloseHandle(token);
    Some(cua_driver_uia::AuthorizedParentProof {
        pid,
        creation_time,
        image_path,
        user_sid: user_sid?,
        integrity_rid: integrity_rid?,
    })
}

/// Identify the process at the other end of a connected pipe instance.
#[cfg(target_os = "windows")]
unsafe fn named_pipe_client_proof(
    pipe: *mut std::ffi::c_void,
) -> Option<cua_driver_uia::AuthorizedParentProof> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetNamedPipeClientProcessId(
            pipe: *mut std::ffi::c_void,
            client_process_id: *mut u32,
        ) -> i32;
        fn OpenProcess(
            desired_access: u32,
            inherit_handle: i32,
            process_id: u32,
        ) -> *mut std::ffi::c_void;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    let mut client_process_id = 0_u32;
    if GetNamedPipeClientProcessId(pipe, &mut client_process_id) == 0 || client_process_id == 0 {
        return None;
    }
    let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, client_process_id);
    if process.is_null() {
        return None;
    }
    let proof = process_proof(process, client_process_id);
    let _ = CloseHandle(process);
    proof
}

/// Open the authorized parent, prove its identity, and exit when it exits.
///
/// The handle stays open for the worker's lifetime: while any handle to a
/// process is open Windows does not reuse its id, so the id in the proof
/// keeps naming this parent for as long as the worker serves it.
#[cfg(target_os = "windows")]
unsafe fn bind_authorized_parent(
    launch: &cua_driver_uia::AuthorizedParentArgs,
    worker_user_sid: &str,
) -> anyhow::Result<cua_driver_uia::AuthorizedParentProof> {
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(
            desired_access: u32,
            inherit_handle: i32,
            process_id: u32,
        ) -> *mut std::ffi::c_void;
        fn WaitForSingleObject(handle: *mut std::ffi::c_void, milliseconds: u32) -> u32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const INFINITE: u32 = 0xffff_ffff;
    const WAIT_OBJECT_0: u32 = 0;
    let parent_pid = launch.pid;
    let parent = OpenProcess(
        PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
        0,
        parent_pid,
    );
    if parent.is_null() {
        anyhow::bail!("open authorized parent process {parent_pid}");
    }
    let proof = match process_proof(parent, parent_pid) {
        Some(proof) => proof,
        None => {
            let _ = CloseHandle(parent);
            anyhow::bail!("identify authorized parent process {parent_pid}");
        }
    };
    if let Err(mismatch) = cua_driver_uia::verify_startup_parent(&proof, launch, worker_user_sid) {
        let _ = CloseHandle(parent);
        anyhow::bail!("refuse authorized parent process {parent_pid}: {mismatch}");
    }
    let parent_handle = parent as usize;
    std::thread::spawn(move || {
        let parent = parent_handle as *mut std::ffi::c_void;
        let wait = unsafe { WaitForSingleObject(parent, INFINITE) };
        // A failed wait would leave the worker serving a parent whose id may
        // be reused once this handle closes, so it exits either way.
        std::process::exit(if wait == WAIT_OBJECT_0 { 0 } else { 1 });
    });
    Ok(proof)
}

#[cfg(target_os = "windows")]
fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let launch = cua_driver_uia::parse_authorized_parent(std::env::args().skip(1))
        .map_err(|message| anyhow::anyhow!(message))?;
    let owner_sid = unsafe { current_user_sid_string() }
        .ok_or_else(|| anyhow::anyhow!("resolve current Windows user SID"))?;
    let authorized_parent = unsafe { bind_authorized_parent(&launch, &owner_sid)? };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async_main(authorized_parent, owner_sid))
}

#[cfg(target_os = "windows")]
async fn async_main(
    authorized_parent: cua_driver_uia::AuthorizedParentProof,
    owner_sid: String,
) -> anyhow::Result<()> {
    use std::os::windows::io::AsRawHandle as _;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ServerOptions;

    let registry = std::sync::Arc::new(platform_windows::register_tools());
    let tool_count = registry.iter_defs().count();
    let pipe_path = pipe_path();
    eprintln!("cua-driver-uia: {tool_count} tools registered; listening on {pipe_path}");

    let pipe_sddl = cua_driver_uia::current_user_pipe_sddl(&owner_sid)?;
    let pipe_security = unsafe { security_attrs_from_sddl(&pipe_sddl) }
        .ok_or_else(|| anyhow::anyhow!("build current-user UIAccess pipe security descriptor"))?;
    // Hold the descriptor for the worker lifetime. Windows reclaims it at
    // process exit; every pipe instance receives the same current-user ACL.
    let security_attributes = &pipe_security.0 as *const _ as *mut std::ffi::c_void;
    let create = |first: bool| unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .create_with_security_attributes_raw(pipe_path, security_attributes)
            .map_err(|e| anyhow::anyhow!("create named pipe {pipe_path}: {e}"))
    };

    // The first instance must create the pipe: if another process already
    // holds this name, creation fails instead of joining its pipe. Each later
    // instance is created while the previous one is still open, so the name
    // is never free for another process to take.
    let mut next = create(true)?;
    loop {
        next.connect()
            .await
            .map_err(|e| anyhow::anyhow!("named pipe connect: {e}"))?;
        let server = std::mem::replace(&mut next, create(false)?);

        let client_proof =
            unsafe { named_pipe_client_proof(server.as_raw_handle().cast::<std::ffi::c_void>()) };
        if let Err(mismatch) =
            cua_driver_uia::verify_parent_proof(&authorized_parent, client_proof.as_ref())
        {
            tracing::warn!(
                expected_parent_pid = authorized_parent.pid,
                reason = %mismatch,
                "UIAccess named-pipe connection rejected before request parsing"
            );
            let _ = server.disconnect();
            continue;
        }

        let reg = registry.clone();
        tokio::spawn(async move {
            let (reader, mut writer) = tokio::io::split(server);
            let mut lines = BufReader::new(reader).lines();

            while let Ok(Some(line)) = lines.next_line().await {
                let req: PipeRequest = match serde_json::from_str(&line) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = writer
                            .write_all(
                                (serde_json::to_string(&PipeResponse::err(
                                    format!("JSON parse error: {e}"),
                                    65,
                                ))
                                .unwrap()
                                    + "\n")
                                    .as_bytes(),
                            )
                            .await;
                        continue;
                    }
                };

                let resp = handle_request(&reg, req).await;
                let _ = writer
                    .write_all((serde_json::to_string(&resp).unwrap() + "\n").as_bytes())
                    .await;
            }
        });
    }
}

#[cfg(target_os = "windows")]
async fn handle_request(
    reg: &cua_driver_core::tool::ToolRegistry,
    req: PipeRequest,
) -> PipeResponse {
    match req.method.as_str() {
        "list" => {
            let tools: Vec<serde_json::Value> = reg
                .iter_defs()
                .map(|(name, def)| {
                    serde_json::json!({
                        "name": name,
                        "description": def.description,
                        "input_schema": def.input_schema,
                        "read_only": def.read_only,
                        "destructive": def.destructive,
                        "idempotent": def.idempotent,
                        "open_world": def.open_world,
                    })
                })
                .collect();
            PipeResponse::ok(serde_json::json!({ "tools": tools }))
        }
        "describe" => {
            let name = req.name.as_deref().unwrap_or("");
            match reg.get_def(name) {
                Some(def) => PipeResponse::ok(serde_json::json!({
                    "name": def.name,
                    "description": def.description,
                    "input_schema": def.input_schema,
                })),
                None => PipeResponse::err(format!("Unknown tool: {name}"), 64),
            }
        }
        "call" => {
            let raw = req.name.as_deref().unwrap_or("").to_owned();
            let tool_name = if raw == "type_text_chars" {
                "type_text".to_owned()
            } else {
                raw
            };
            let args = req
                .args
                .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
            if reg.get_def(&tool_name).is_none() {
                return PipeResponse::err(format!("Unknown tool: {tool_name}"), 64);
            }
            let result = reg.invoke(&tool_name, args).await;
            let is_err = result.is_error.unwrap_or(false);
            let content: Vec<serde_json::Value> = result
                .content
                .iter()
                .map(|c| match c {
                    cua_driver_core::protocol::Content::Text { text, .. } => {
                        serde_json::json!({"type":"text","text":text})
                    }
                    cua_driver_core::protocol::Content::Image {
                        data, mime_type, ..
                    } => serde_json::json!({"type":"image","data":data,"mimeType":mime_type}),
                })
                .collect();
            let mut result_obj = serde_json::json!({"content": content, "isError": is_err});
            if let Some(sc) = result.structured_content {
                result_obj["structuredContent"] = sc;
            }
            if is_err {
                let msg = result
                    .content
                    .iter()
                    .filter_map(|c| {
                        if let cua_driver_core::protocol::Content::Text { text, .. } = c {
                            Some(text.as_str())
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                PipeResponse::err(msg, 1)
            } else {
                PipeResponse::ok(result_obj)
            }
        }
        "shutdown" => {
            // Worker shutdown is unsupported in the prototype — restarting requires
            // ShellExecute which the main daemon doesn't have a clean path to. Treat
            // as a no-op for now; the supervising launcher can taskkill the process.
            PipeResponse::ok(
                serde_json::json!({"shutdown": false, "reason": "uia worker ignores shutdown"}),
            )
        }
        other => PipeResponse::err(format!("Unknown method: {other}"), 65),
    }
}
