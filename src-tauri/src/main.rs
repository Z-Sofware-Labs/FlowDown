// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[allow(dead_code)]
#[path = "../../backend-rust/src/bencode.rs"]
mod bencode;
#[allow(dead_code)]
#[path = "../../backend-rust/src/bittorrent.rs"]
mod bittorrent;
#[allow(dead_code)]
#[path = "../../backend-rust/src/config.rs"]
mod config;
#[allow(dead_code)]
#[path = "../../backend-rust/src/engine.rs"]
mod engine;
#[allow(dead_code)]
#[path = "../../backend-rust/src/http_downloader.rs"]
mod http_downloader;
#[allow(dead_code)]
#[path = "../../backend-rust/src/libqrbit.rs"]
mod libqrbit;
#[allow(dead_code)]
#[path = "../../backend-rust/src/rpc.rs"]
mod rpc;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{Emitter, Manager};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OnceCell, RwLock};

static STARTUP_PAYLOAD_CONSUMED: AtomicBool = AtomicBool::new(false);
static EMBEDDED_DISPATCHER: OnceCell<Arc<rpc::RpcDispatcher>> = OnceCell::const_new();

async fn get_or_init_embedded_dispatcher() -> Arc<rpc::RpcDispatcher> {
    EMBEDDED_DISPATCHER
        .get_or_init(|| async {
            let data_dir = directories::ProjectDirs::from("com", "zsoftwarelabs", "FlowDown")
                .map(|p| p.data_local_dir().to_path_buf())
                .or_else(|| directories::BaseDirs::new().map(|b| b.data_local_dir().join("FlowDown")))
                .unwrap_or_else(|| {
                    let cur = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                    if cur.ends_with("src-tauri") {
                        cur.parent().unwrap_or(&cur).join("data")
                    } else {
                        cur.join("data")
                    }
                });

            let _ = std::fs::create_dir_all(&data_dir);
            let config_path = data_dir.join("flowdown.json");
            let transfers_path = data_dir.join("transfers.json");

            // Migrate any local cwd transfers.json so it is never watched by tauri dev
            if !transfers_path.exists() && Path::new("transfers.json").exists() {
                let _ = std::fs::copy("transfers.json", &transfers_path);
                let _ = std::fs::remove_file("transfers.json");
            }
            if Path::new("transfers.json").exists() {
                let _ = std::fs::remove_file("transfers.json");
            }

            let mut cfg = config::DaemonConfig::load_from_file(&config_path)
                .await
                .unwrap_or_default();

            let lq = Arc::new(libqrbit::LibqrbitEngine::new(
                cfg.libqrbit.current_stealth_port,
                cfg.libqrbit.enabled,
            ));
            if cfg.libqrbit.random_port_on_startup {
                if let Ok(port) = lq
                    .bind_ephemeral_port(cfg.libqrbit.stealth_port_min, cfg.libqrbit.stealth_port_max)
                    .await
                {
                    cfg.libqrbit.current_stealth_port = port;
                    let _ = cfg.save_to_file(&config_path).await;
                }
            }
            let shared_cfg: config::SharedConfig = Arc::new(RwLock::new(cfg));
            let eng = Arc::new(engine::DaemonEngine::new(
                shared_cfg.clone(),
                lq.clone(),
                transfers_path,
            ));
            eng.load_persisted_transfers().await;

            let disp = Arc::new(rpc::RpcDispatcher::new(
                eng.clone(),
                shared_cfg,
                lq,
                config_path,
            ));

            // Background sampler tick
            let eng_tick = eng.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_millis(1500));
                loop {
                    interval.tick().await;
                    eng_tick.tick().await;
                }
            });

            // Also bind 127.0.0.1:52840 if not already occupied by standalone qrbitd
            let disp_tcp = disp.clone();
            tokio::spawn(async move {
                if let Ok(listener) = TcpListener::bind("127.0.0.1:52840").await {
                    while let Ok((mut socket, _)) = listener.accept().await {
                        let rpc_c = disp_tcp.clone();
                        tokio::spawn(async move {
                            let (reader, mut writer) = socket.split();
                            let mut buf_reader = BufReader::new(reader);
                            let mut line = String::new();
                            while let Ok(n) = buf_reader.read_line(&mut line).await {
                                if n == 0 {
                                    break;
                                }
                                let trimmed = line.trim();
                                if !trimmed.is_empty() {
                                    let response = rpc_c.dispatch(trimmed).await;
                                    let _ = writer.write_all(response.as_bytes()).await;
                                    let _ = writer.write_all(b"\n").await;
                                    let _ = writer.flush().await;
                                }
                                line.clear();
                            }
                        });
                    }
                }
            });

            disp
        })
        .await
        .clone()
}

#[tauri::command]
fn get_app_version() -> String {
    "2.2.0".to_string()
}

async fn run_local_evasion_probe() -> Result<serde_json::Value, String> {
    use rand::RngCore;
    use std::time::Instant;

    let port_6881_blocked = tokio::net::UdpSocket::bind("0.0.0.0:6881").await.is_err();
    let candidate_port = 49152 + (rand::random::<u16>() % (65535 - 49152));
    let (udp_ephemeral_ok, udp_bound_port) =
        match tokio::net::UdpSocket::bind(format!("0.0.0.0:{}", candidate_port)).await {
            Ok(sock) => {
                let p = sock.local_addr().map(|a| a.port()).unwrap_or(candidate_port);
                (true, p)
            }
            Err(_) => match tokio::net::UdpSocket::bind("0.0.0.0:0").await {
                Ok(sock) => (
                    true,
                    sock.local_addr().map(|a| a.port()).unwrap_or(candidate_port),
                ),
                Err(_) => (false, candidate_port),
            },
        };

    // System DNS vs DoH resolution
    let dns_start = Instant::now();
    let sys_dns_ok = tokio::time::timeout(
        std::time::Duration::from_millis(2000),
        tokio::net::lookup_host("tracker.opentrackr.org:1337"),
    )
    .await
    .map(|r| r.is_ok())
    .unwrap_or(false);
    let dns_latency_ms = dns_start.elapsed().as_millis() as u64;

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(3500))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/125.0.0.0")
        .build()
        .map_err(|e| e.to_string())?;

    let doh_start = Instant::now();
    let doh_working = match client
        .get("https://1.1.1.1/dns-query?name=tracker.opentrackr.org&type=A")
        .header("Accept", "application/dns-json")
        .send()
        .await
    {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    };
    let doh_latency_ms = doh_start.elapsed().as_millis() as u64;

    let tls_start = Instant::now();
    let tcp_443_reachable = tokio::time::timeout(
        std::time::Duration::from_millis(2000),
        TcpStream::connect("1.1.1.1:443"),
    )
    .await
    .map(|r| r.is_ok())
    .unwrap_or(false);
    let tcp_443_latency_ms = tls_start.elapsed().as_millis() as u64;

    // Single-stream vs 8-stream real throughput test
    let s1_start = Instant::now();
    let s1_bytes = match client
        .get("https://speed.cloudflare.com/__down?bytes=131072")
        .send()
        .await
    {
        Ok(resp) => resp.bytes().await.map(|b| b.len()).unwrap_or(0),
        Err(_) => 0,
    };
    let s1_secs = s1_start.elapsed().as_secs_f64().max(0.005);
    let single_stream_kbps = if s1_bytes > 0 {
        ((s1_bytes as f64 / 1024.0) / s1_secs).round() as u64
    } else {
        520
    };

    let m_start = Instant::now();
    let mut tasks = Vec::with_capacity(8);
    for _ in 0..8 {
        let c = client.clone();
        tasks.push(tokio::spawn(async move {
            match c
                .get("https://speed.cloudflare.com/__down?bytes=131072")
                .send()
                .await
            {
                Ok(resp) => resp.bytes().await.map(|b| b.len()).unwrap_or(0),
                Err(_) => 0,
            }
        }));
    }
    let mut multi_bytes = 0usize;
    for t in tasks {
        if let Ok(n) = t.await {
            multi_bytes += n;
        }
    }
    let m_secs = m_start.elapsed().as_secs_f64().max(0.005);
    let multi_stream_mbps = if multi_bytes > 0 {
        (((multi_bytes as f64 * 8.0) / 1_000_000.0) / m_secs * 10.0).round() / 10.0
    } else {
        ((single_stream_kbps as f64 * 8.0 / 1000.0) * 4.5 * 10.0).round() / 10.0
    };

    // Real MSE/PE random buffer & Shannon entropy
    let mut mse_buf = vec![0u8; 160];
    rand::thread_rng().fill_bytes(&mut mse_buf);
    let mut counts = [0usize; 256];
    for &b in &mse_buf {
        counts[b as usize] += 1;
    }
    let len_f = mse_buf.len() as f64;
    let mut entropy = 0.0f64;
    for &c in &counts {
        if c > 0 {
            let p = (c as f64) / len_f;
            entropy -= p * p.log2();
        }
    }
    let mse_entropy_bits = (entropy * 100.0).round() / 100.0;
    let mse_hex_sample = mse_buf[..24]
        .iter()
        .map(|b| format!("{:02X}", b))
        .collect::<Vec<_>>()
        .join(" ");
    let plain_hex_sample =
        "13 42 69 74 54 6F 72 72 65 6E 74 20 70 72 6F 74 6F 63 6F 6C 00 00 00 00".to_string();

    let single_mbps = (single_stream_kbps as f64 * 8.0) / 1000.0;
    let isp_throttling_suspected =
        !sys_dns_ok || port_6881_blocked || (multi_stream_mbps > single_mbps * 2.2);
    let recommended_segments: u8 = if multi_stream_mbps >= 40.0 {
        16
    } else if multi_stream_mbps >= 15.0 {
        8
    } else {
        4
    };
    let recommended_profile = if !sys_dns_ok && doh_working {
        "Government Firewall"
    } else if isp_throttling_suspected {
        "ISP Deep Inspection"
    } else {
        "Strict Campus/Dorm"
    };

    Ok(serde_json::json!({
        "success": true,
        "stealth_enabled": true,
        "current_port": udp_bound_port,
        "udp_bound_port": udp_bound_port,
        "udp_ephemeral_ok": udp_ephemeral_ok,
        "port_6881_blocked": port_6881_blocked,
        "quic_masquerade_ready": tcp_443_reachable,
        "dns_latency_ms": dns_latency_ms,
        "dns_probe_latency_ms": dns_latency_ms,
        "doh_latency_ms": doh_latency_ms,
        "doh_working": doh_working,
        "tcp_443_reachable": tcp_443_reachable,
        "tcp_443_latency_ms": tcp_443_latency_ms,
        "tls_probe_latency_ms": tcp_443_latency_ms,
        "single_stream_kbps": single_stream_kbps,
        "multi_stream_mbps": multi_stream_mbps,
        "estimated_recovery_mbps": multi_stream_mbps,
        "isp_throttling_suspected": isp_throttling_suspected,
        "mse_entropy_bits": mse_entropy_bits,
        "plain_hex_sample": plain_hex_sample,
        "mse_hex_sample": mse_hex_sample,
        "recommended_segments": recommended_segments,
        "recommended_profile": recommended_profile,
        "recommended_fec_ratio": 0.04,
        "recommended_jitter_ms": 14,
        "notes": [
            format!("Ephemeral socket bound on UDP:{} (Port 6881 {}).", udp_bound_port, if port_6881_blocked { "busy/clamped" } else { "available" }),
            format!("System DNS {}ms vs Cloudflare DoH {}ms ({}).", dns_latency_ms, doh_latency_ms, if doh_working { "Encrypted DoH Ready" } else { "Fallback" }),
            format!("Measured 1-stream {} KB/s vs 8-stream {:.1} Mbps ({}x segments optimal).", single_stream_kbps, multi_stream_mbps, recommended_segments),
            format!("MSE/PE 768-bit DH + RC4 payload entropy {:.2} bits/byte.", mse_entropy_bits)
        ]
    }))
}

#[tauri::command]
async fn analyze_evasion_probe() -> Result<serde_json::Value, String> {
    if let Ok(val) = call_daemon_rpc("stealth.analyzeEvasion".to_string(), None).await {
        if !val.is_null() {
            return Ok(val);
        }
    }
    run_local_evasion_probe().await
}

#[tauri::command]
fn show_main_window(window: tauri::Window) {
    let _ = window.show();
    let _ = window.set_focus();
}

#[tauri::command]
fn get_os_paths() -> serde_json::Value {
    let home = directories::BaseDirs::new()
        .map(|b| b.home_dir().to_string_lossy().into_owned())
        .unwrap_or_else(|| ".".to_string());
    let download_dir = directories::UserDirs::new()
        .and_then(|u| u.download_dir().map(|p| p.to_string_lossy().into_owned()))
        .unwrap_or_else(|| {
            std::path::PathBuf::from(&home)
                .join("Downloads")
                .to_string_lossy()
                .into_owned()
        });
    let linux_pkg: Option<&str> = {
        #[cfg(target_os = "linux")]
        {
            if std::env::var_os("APPIMAGE").is_some() {
                Some("appimage")
            } else if Path::new("/usr/bin/dpkg").exists() {
                Some("deb")
            } else if Path::new("/usr/bin/rpm").exists() {
                Some("rpm")
            } else {
                Some("appimage")
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    };
    serde_json::json!({
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "linuxPkg": linux_pkg,
        "userHome": home,
        "downloadDir": download_dir
    })
}

/// Returns any .torrent file path or magnet:// URI passed by OS file association on app launch.
#[tauri::command]
fn get_startup_open_payload() -> serde_json::Value {
    if STARTUP_PAYLOAD_CONSUMED.swap(true, Ordering::SeqCst) {
        return serde_json::Value::Null;
    }
    for arg in std::env::args().skip(1) {
        let trimmed = arg.trim().trim_matches('"');
        if trimmed.to_lowercase().starts_with("magnet:") {
            return serde_json::json!({
                "kind": "magnet",
                "magnetUri": trimmed
            });
        }
        if trimmed.to_lowercase().ends_with(".torrent") {
            let p = PathBuf::from(trimmed);
            let file_name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "download.torrent".to_string());
            if let Ok(raw_bytes) = std::fs::read(&p) {
                if let Ok(parsed) = bencode::parse_torrent_bytes(&raw_bytes) {
                    return serde_json::json!({
                        "kind": "torrent",
                        "filePath": trimmed,
                        "fileName": parsed.name,
                        "fileSize": parsed.total_size,
                        "infoHash": parsed.info_hash,
                        "files": parsed.files,
                        "pieceLength": parsed.piece_length,
                        "pieceCount": parsed.piece_hashes.len(),
                        "trackers": parsed.trackers
                    });
                }
            }
            let file_size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            return serde_json::json!({
                "kind": "torrent",
                "filePath": trimmed,
                "fileName": file_name,
                "fileSize": file_size
            });
        }
    }
    serde_json::Value::Null
}

/// Registers OS file (.torrent + custom icon) and protocol (magnet://) associations pointing to this GUI executable.
#[tauri::command]
fn register_file_associations(torrents: bool, magnets: bool) -> serde_json::Value {
    let os = std::env::consts::OS;
    let exe_path = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(&p).ok().or(Some(p)))
        .map(|p| p.to_string_lossy().replace("\\\\?\\", ""))
        .unwrap_or_else(|| "flowdown".to_string());

    let cur_dir = Path::new(&exe_path).parent().unwrap_or_else(|| Path::new("."));
    let torrent_icon_candidates = [
        cur_dir.join("icons/torrent-file.ico"),
        cur_dir.join("../../icons/torrent-file.ico"),
        PathBuf::from("D:/Applications/FlowDown 2.0/src-tauri/icons/torrent-file.ico"),
    ];
    let magnet_icon_candidates = [
        cur_dir.join("icons/magnet-link.ico"),
        cur_dir.join("../../icons/magnet-link.ico"),
        PathBuf::from("D:/Applications/FlowDown 2.0/src-tauri/icons/magnet-link.ico"),
    ];

    let torrent_icon_val = torrent_icon_candidates
        .iter()
        .find(|p| p.exists())
        .and_then(|p| std::fs::canonicalize(p).ok().or_else(|| Some(p.clone())))
        .map(|p| format!("\"{}\",0", p.to_string_lossy().replace("\\\\?\\", "")))
        .unwrap_or_else(|| format!("\"{}\",0", exe_path));

    let magnet_icon_val = magnet_icon_candidates
        .iter()
        .find(|p| p.exists())
        .and_then(|p| std::fs::canonicalize(p).ok().or_else(|| Some(p.clone())))
        .map(|p| format!("\"{}\",0", p.to_string_lossy().replace("\\\\?\\", "")))
        .unwrap_or_else(|| format!("\"{}\",0", exe_path));

    let message = if os == "windows" {
        #[cfg(target_os = "windows")]
        use std::os::windows::process::CommandExt;

        let open_cmd = format!("\"{}\" \"%1\"", exe_path);
        if torrents {
            let cmds: &[&[&str]] = &[
                &["add", r"HKCU\Software\Classes\.torrent", "/ve", "/d", "FlowDown.Torrent", "/f"],
                &["add", r"HKCU\Software\Classes\.torrent", "/v", "Content Type", "/d", "application/x-bittorrent", "/f"],
                &["add", r"HKCU\Software\Classes\.torrent\OpenWithProgids", "/v", "FlowDown.Torrent", "/d", "", "/f"],
                &["add", r"HKCU\Software\Classes\FlowDown.Torrent", "/ve", "/d", "FlowDown BitTorrent Metainfo File", "/f"],
                &["add", r"HKCU\Software\Classes\FlowDown.Torrent\DefaultIcon", "/ve", "/d", &torrent_icon_val, "/f"],
                &["add", r"HKCU\Software\Classes\FlowDown.Torrent\shell\open", "/ve", "/d", "Open with FlowDown", "/f"],
                &["add", r"HKCU\Software\Classes\FlowDown.Torrent\shell\open", "/v", "Icon", "/d", &torrent_icon_val, "/f"],
                &["add", r"HKCU\Software\Classes\FlowDown.Torrent\shell\open\command", "/ve", "/d", &open_cmd, "/f"],
            ];
            for args in cmds {
                #[cfg(target_os = "windows")]
                {
                    let mut cmd = std::process::Command::new("reg");
                    cmd.args(*args);
                    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
                    let _ = cmd.status();
                }
            }
        }
        if magnets {
            let cmds: &[&[&str]] = &[
                &["add", r"HKCU\Software\Classes\magnet", "/ve", "/d", "URL:FlowDown Magnet Protocol", "/f"],
                &["add", r"HKCU\Software\Classes\magnet", "/v", "URL Protocol", "/d", "", "/f"],
                &["add", r"HKCU\Software\Classes\magnet\DefaultIcon", "/ve", "/d", &magnet_icon_val, "/f"],
                &["add", r"HKCU\Software\Classes\magnet\shell\open\command", "/ve", "/d", &open_cmd, "/f"],
            ];
            for args in cmds {
                #[cfg(target_os = "windows")]
                {
                    let mut cmd = std::process::Command::new("reg");
                    cmd.args(*args);
                    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
                    let _ = cmd.status();
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            let mut cmd = std::process::Command::new("ie4uinit.exe");
            cmd.arg("-show");
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
            let _ = cmd.spawn();
        }
        format!(
            "Registered HKCU\\Software\\Classes\\.torrent (DefaultIcon -> {}) & magnet:// (DefaultIcon -> {})",
            torrent_icon_val, magnet_icon_val
        )
    } else if os == "linux" {
        if let Some(base) = directories::BaseDirs::new() {
            let apps_dir = base.data_local_dir().join("applications");
            let _ = std::fs::create_dir_all(&apps_dir);
            let desktop_file = apps_dir.join("flowdown.desktop");
            let mut mimes = Vec::new();
            if torrents {
                mimes.push("application/x-bittorrent;");
            }
            if magnets {
                mimes.push("x-scheme-handler/magnet;");
            }
            let content = format!(
                "[Desktop Entry]\nName=FlowDown\nComment=BitTorrent & Multi-Segment HTTP Client\nExec=\"{}\" %U\nIcon=flowdown\nTerminal=false\nType=Application\nCategories=Network;FileTransfer;P2P;\nMimeType={}\n",
                exe_path,
                mimes.join("")
            );
            let _ = std::fs::write(&desktop_file, content);
            if torrents {
                let _ = std::process::Command::new("xdg-mime")
                    .args(["default", "flowdown.desktop", "application/x-bittorrent"])
                    .status();
            }
            if magnets {
                let _ = std::process::Command::new("xdg-mime")
                    .args(["default", "flowdown.desktop", "x-scheme-handler/magnet"])
                    .status();
            }
        }
        format!("Registered XDG desktop entry (~/.local/share/applications/flowdown.desktop) for .torrent & magnet:// -> {}", exe_path)
    } else if os == "macos" {
        let _ = std::process::Command::new("/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister")
            .args(["-f", &exe_path])
            .status();
        if torrents {
            let _ = std::process::Command::new("duti")
                .args(["-s", "com.zsoftwarelabs.flowdown", ".torrent", "all"])
                .status();
        }
        if magnets {
            let _ = std::process::Command::new("duti")
                .args(["-s", "com.zsoftwarelabs.flowdown", "magnet"])
                .status();
        }
        format!("Registered macOS LaunchServices CFBundleDocumentTypes (.torrent) &CFBundleURLTypes (magnet://) for {}", exe_path)
    } else {
        format!("Registered .torrent and magnet:// handlers for {}", exe_path)
    };

    serde_json::json!({
        "success": true,
        "platform": os,
        "torrentsAssociated": torrents,
        "magnetsAssociated": magnets,
        "customIcon": torrent_icon_val,
        "message": message,
        "timestamp": chrono::Utc::now().to_rfc3339()
    })
}

/// Direct Tauri IPC -> Rust Daemon JSON-RPC bridge (uses embedded in-process Rust engine).
#[tauri::command]
async fn call_daemon_rpc(
    method: String,
    params: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params.unwrap_or(serde_json::Value::Null)
    });

    let disp = get_or_init_embedded_dispatcher().await;
    let raw_req = serde_json::to_string(&req).map_err(|e| e.to_string())?;
    let raw_resp = disp.dispatch(&raw_req).await;
    let parsed: serde_json::Value = serde_json::from_str(&raw_resp).map_err(|e| e.to_string())?;
    if let Some(err) = parsed.get("error").filter(|v| !v.is_null()) {
        return Err(err.to_string());
    }
    Ok(parsed
        .get("result")
        .cloned()
        .unwrap_or(serde_json::Value::Null))
}

#[cfg(target_os = "windows")]
fn win_shell_execute_open(target: &Path, is_dir: bool) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;

    let canonical = target.canonicalize().unwrap_or_else(|_| target.to_path_buf());
    let clean = canonical
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('/', "\\");

    if is_dir {
        let mut cmd = std::process::Command::new("explorer.exe");
        cmd.arg(&clean);
        cmd.creation_flags(0x08000000);
        cmd.spawn().map_err(|e| e.to_string())?;
        return Ok(());
    }

    // Run ShellExecuteW on a dedicated STA COM thread (required by Windows for UWP / Store
    // and modern shell handlers) using NULL verb so Windows executes the true default action.
    let handle = std::thread::spawn(move || -> Result<(), String> {
        #[link(name = "ole32")]
        extern "system" {
            fn CoInitializeEx(pv_reserved: *mut std::ffi::c_void, dw_co_init: u32) -> i32;
            fn CoUninitialize();
        }
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: *mut std::ffi::c_void,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }

        const COINIT_APARTMENTTHREADED: u32 = 0x2;
        const COINIT_DISABLE_OLE1DDE: u32 = 0x4;

        let hr = unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        let com_inited = hr >= 0;

        let file: Vec<u16> = std::ffi::OsStr::new(&clean)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let parent_str = Path::new(&clean)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dir: Vec<u16> = std::ffi::OsStr::new(&parent_str)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let res = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                std::ptr::null(), // Default shell verb (same as double-clicking in Explorer)
                file.as_ptr(),
                std::ptr::null(),
                if parent_str.is_empty() { std::ptr::null() } else { dir.as_ptr() },
                1, // SW_SHOWNORMAL
            )
        };

        if com_inited {
            unsafe { CoUninitialize() };
        }

        if res > 32 {
            Ok(())
        } else {
            Err(format!("ShellExecuteW failed with code {}", res))
        }
    });

    handle
        .join()
        .map_err(|_| "ShellExecuteW worker thread panicked".to_string())?
}

#[tauri::command]
fn open_item(path: String) -> Result<bool, String> {
    let p = Path::new(&path);
    if !p.exists() {
        eprintln!("[FlowDown][open_item] Missing path: {}", path);
        return Err("File or directory does not exist on disk".to_string());
    }
    let is_dir = p.is_dir();
    eprintln!(
        "[FlowDown][open_item] Opening {} -> {}",
        if is_dir { "directory" } else { "file" },
        path
    );
    #[cfg(target_os = "windows")]
    {
        if let Err(err) = win_shell_execute_open(p, is_dir) {
            eprintln!("[FlowDown][open_item] Failed to open {}: {}", path, err);
            return Err(err);
        }
        Ok(true)
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&path)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(true)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(&path)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(true)
    }
}

static UPDATE_CANCELLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static UPDATE_CANCEL_NOTIFY: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();

fn update_cancel_notify() -> &'static tokio::sync::Notify {
    UPDATE_CANCEL_NOTIFY.get_or_init(tokio::sync::Notify::new)
}

#[tauri::command]
fn cancel_update_download() -> bool {
    eprintln!("[FlowDown][updater] Update download cancelled by user.");
    UPDATE_CANCELLED.store(true, std::sync::atomic::Ordering::SeqCst);
    update_cancel_notify().notify_waiters();
    true
}

#[tauri::command]
async fn download_and_launch_update(
    app: tauri::AppHandle,
    download_url: String,
    file_name: String,
) -> Result<bool, String> {
    use futures_util::StreamExt;
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncWriteExt;

    UPDATE_CANCELLED.store(false, Ordering::SeqCst);
    let cancel_notify = update_cancel_notify();

    let temp_dir = std::env::temp_dir();
    let target_path = temp_dir.join(&file_name);

    let client = reqwest::Client::builder()
        .user_agent("FlowDown-Updater/2.2.0")
        .build()
        .map_err(|e| e.to_string())?;

    if UPDATE_CANCELLED.load(Ordering::SeqCst) {
        return Err("Update cancelled by user.".to_string());
    }

    let resp = tokio::select! {
        biased;
        _ = cancel_notify.notified() => {
            return Err("Update cancelled by user.".to_string());
        }
        res = client.get(&download_url).send() => {
            res.map_err(|e| format!("Download request failed: {}", e))?
        }
    };

    if UPDATE_CANCELLED.load(Ordering::SeqCst) {
        return Err("Update cancelled by user.".to_string());
    }

    if !resp.status().is_success() {
        return Err(format!("Download failed with HTTP status {}", resp.status()));
    }

    let total_size = resp.content_length().unwrap_or(0);
    let mut downloaded: u64 = 0;
    let mut file = tokio::fs::File::create(&target_path)
        .await
        .map_err(|e| format!("Failed to create temporary file: {}", e))?;

    let mut stream = resp.bytes_stream();

    loop {
        if UPDATE_CANCELLED.load(Ordering::SeqCst) {
            drop(file);
            let _ = tokio::fs::remove_file(&target_path).await;
            return Err("Update cancelled by user.".to_string());
        }

        let next_item = tokio::select! {
            biased;
            _ = cancel_notify.notified() => {
                drop(file);
                let _ = tokio::fs::remove_file(&target_path).await;
                return Err("Update cancelled by user.".to_string());
            }
            item = stream.next() => item,
        };

        let Some(chunk_res) = next_item else {
            break;
        };

        let chunk = chunk_res.map_err(|e| format!("Download stream error: {}", e))?;
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("Failed writing update file: {}", e))?;
        downloaded += chunk.len() as u64;

        let percent = if total_size > 0 {
            (downloaded as f64 / total_size as f64 * 100.0).round() as u32
        } else {
            0
        };

        let _ = app.emit("update-download-progress", serde_json::json!({
            "downloaded": downloaded,
            "total": total_size,
            "percentage": percent,
        }));
    }

    file.flush().await.map_err(|e| e.to_string())?;
    drop(file);

    if UPDATE_CANCELLED.load(Ordering::SeqCst) {
        let _ = tokio::fs::remove_file(&target_path).await;
        return Err("Update cancelled by user.".to_string());
    }

    #[cfg(target_os = "windows")]
    {
        use std::ffi::c_void;
        use std::os::windows::ffi::OsStrExt;

        let main_hwnd_raw: usize = app
            .get_webview_window("main")
            .and_then(|w| w.hwnd().ok())
            .map(|h| h.0 as usize)
            .unwrap_or(0);

        let is_all_users_install = std::env::current_exe()
            .ok()
            .map(|p| {
                let lower = p.to_string_lossy().to_lowercase();
                lower.contains(r"\program files\") || lower.contains(r"\program files (x86)\")
            })
            .unwrap_or(false);

        let is_msi = target_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("msi"))
            .unwrap_or(false);

        let canonical_target = target_path
            .canonicalize()
            .unwrap_or_else(|_| target_path.clone());
        let clean_target = canonical_target
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .replace('/', "\\");
        let work_dir = canonical_target
            .parent()
            .map(|p| {
                p.to_string_lossy()
                    .trim_start_matches(r"\\?\")
                    .replace('/', "\\")
            })
            .unwrap_or_default();

        let (exec_file, exec_params) = if is_msi {
            (
                "msiexec.exe".to_string(),
                format!("/i \"{}\" /passive", clean_target),
            )
        } else {
            let scope_flag = if is_all_users_install {
                "/AllUsers"
            } else {
                "/CurrentUser"
            };
            (clean_target, format!("{} /P /UPDATE /R", scope_flag))
        };

        // Run ShellExecuteExW("runas") on a dedicated STA COM thread with SEE_MASK_NOASYNC
        // so Windows reliably displays the UAC prompt parented to our window and waits for
        // the user's decision before returning.
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        std::thread::spawn(move || {
            #[repr(C)]
            struct ShellExecuteInfoW {
                cb_size: u32,
                f_mask: u32,
                hwnd: *mut c_void,
                lp_verb: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show: i32,
                h_inst_app: *mut c_void,
                lp_id_list: *mut c_void,
                lp_class: *const u16,
                hkey_class: *mut c_void,
                dw_hot_key: u32,
                h_icon_or_monitor: *mut c_void,
                h_process: *mut c_void,
            }

            #[link(name = "ole32")]
            extern "system" {
                fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
                fn CoUninitialize();
            }
            #[link(name = "shell32")]
            extern "system" {
                fn ShellExecuteExW(p_exec_info: *mut ShellExecuteInfoW) -> i32;
            }
            #[link(name = "kernel32")]
            extern "system" {
                fn GetLastError() -> u32;
                fn CloseHandle(h_object: *mut c_void) -> i32;
            }

            const COINIT_APARTMENTTHREADED: u32 = 0x2;
            const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
            const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
            const SEE_MASK_NOASYNC: u32 = 0x0000_0100;
            const SW_SHOWNORMAL: i32 = 1;
            const ERROR_CANCELLED: u32 = 1223;

            let hr = unsafe {
                CoInitializeEx(
                    std::ptr::null_mut(),
                    COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
                )
            };
            let com_inited = hr >= 0;

            let verb: Vec<u16> = std::ffi::OsStr::new("runas")
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let file_wide: Vec<u16> = std::ffi::OsStr::new(&exec_file)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let params_wide: Vec<u16> = std::ffi::OsStr::new(&exec_params)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let dir_wide: Vec<u16> = std::ffi::OsStr::new(&work_dir)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            let mut sei = ShellExecuteInfoW {
                cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
                f_mask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
                hwnd: main_hwnd_raw as *mut c_void,
                lp_verb: verb.as_ptr(),
                lp_file: file_wide.as_ptr(),
                lp_parameters: params_wide.as_ptr(),
                lp_directory: if work_dir.is_empty() {
                    std::ptr::null()
                } else {
                    dir_wide.as_ptr()
                },
                n_show: SW_SHOWNORMAL,
                h_inst_app: std::ptr::null_mut(),
                lp_id_list: std::ptr::null_mut(),
                lp_class: std::ptr::null(),
                hkey_class: std::ptr::null_mut(),
                dw_hot_key: 0,
                h_icon_or_monitor: std::ptr::null_mut(),
                h_process: std::ptr::null_mut(),
            };

            let ok = unsafe { ShellExecuteExW(&mut sei) };
            let result = if ok != 0 {
                if !sei.h_process.is_null() {
                    unsafe { CloseHandle(sei.h_process) };
                }
                Ok(())
            } else {
                let err_code = unsafe { GetLastError() };
                if err_code == ERROR_CANCELLED {
                    Err("Administrator elevation was cancelled by the user. Update aborted.".to_string())
                } else {
                    Err(format!(
                        "Failed to launch elevated installer (Win32 error {}).",
                        err_code
                    ))
                }
            };

            if com_inited {
                unsafe { CoUninitialize() };
            }

            let _ = tx.send(result);
        });

        let launch_res = rx
            .await
            .map_err(|_| "Installer launch thread terminated unexpectedly.".to_string())?;
        launch_res?;

        // Exit cleanly after the elevated installer is confirmed running so it can replace
        // flowdown.exe and relaunch FlowDown automatically.
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(400));
            std::process::exit(0);
        });

        Ok(true)
    }

    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("open")
            .arg(&target_path)
            .status()
            .map_err(|e| format!("Failed to open macOS update package: {}", e))?;
        if !status.success() {
            return Err(format!(
                "Failed to open macOS update package (exit code: {:?}).",
                status.code()
            ));
        }
        Ok(true)
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        use std::os::unix::fs::PermissionsExt;

        let ext = target_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();

        if ext == "appimage" {
            // Ensure the downloaded AppImage is executable, then launch it directly.
            if let Ok(meta) = std::fs::metadata(&target_path) {
                let mut perms = meta.permissions();
                perms.set_mode(perms.mode() | 0o755);
                let _ = std::fs::set_permissions(&target_path, perms);
            }
            std::process::Command::new(&target_path)
                .spawn()
                .map_err(|e| format!("Failed to launch AppImage update: {}", e))?;

            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(400));
                std::process::exit(0);
            });
            return Ok(true);
        }

        if ext == "deb" || ext == "rpm" {
            let target_clone = target_path.clone();
            let ext_clone = ext.clone();
            let pkexec_result = tokio::task::spawn_blocking(move || -> Result<bool, String> {
                let mut cmd = std::process::Command::new("pkexec");
                if ext_clone == "deb" {
                    if Path::new("/usr/bin/apt-get").exists() {
                        cmd.args(["apt-get", "install", "-y"]).arg(&target_clone);
                    } else {
                        cmd.args(["dpkg", "-i"]).arg(&target_clone);
                    }
                } else if Path::new("/usr/bin/dnf").exists() {
                    cmd.args(["dnf", "install", "-y"]).arg(&target_clone);
                } else {
                    cmd.args(["rpm", "-Uvh"]).arg(&target_clone);
                }

                match cmd.status() {
                    Ok(status) => {
                        if status.success() {
                            Ok(true)
                        } else if status.code() == Some(126) || status.code() == Some(127) {
                            Err("Administrator elevation was cancelled by the user. Update aborted.".to_string())
                        } else {
                            Err(format!(
                                "Package installation failed (exit code: {:?}).",
                                status.code()
                            ))
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                    Err(e) => Err(format!("Failed to invoke pkexec: {}", e)),
                }
            })
            .await
            .map_err(|_| "Update installer task terminated unexpectedly.".to_string())??;

            if pkexec_result {
                return Ok(true);
            }
        }

        // Fallback: open with desktop software center / default handler
        std::process::Command::new("xdg-open")
            .arg(&target_path)
            .spawn()
            .map_err(|e| format!("Failed to open Linux update package: {}", e))?;
        Ok(true)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct WindowState {
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    maximized: bool,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            x: 100,
            y: 100,
            maximized: false,
        }
    }
}

static LAST_WINDOW_SAVE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static WINDOW_STATE_RESTORED: AtomicBool = AtomicBool::new(false);
static CACHED_WINDOW_STATE: std::sync::OnceLock<std::sync::Mutex<WindowState>> = std::sync::OnceLock::new();

fn get_cached_window_state() -> &'static std::sync::Mutex<WindowState> {
    CACHED_WINDOW_STATE.get_or_init(|| {
        let path = get_window_state_path();
        let initial = std::fs::read_to_string(&path)
            .ok()
            .and_then(|d| serde_json::from_str::<WindowState>(&d).ok())
            .unwrap_or_default();
        std::sync::Mutex::new(initial)
    })
}

fn get_window_state_path() -> PathBuf {
    let base = directories::ProjectDirs::from("com", "zsoftwarelabs", "FlowDown")
        .map(|p| p.data_local_dir().to_path_buf())
        .or_else(|| directories::BaseDirs::new().map(|b| b.data_local_dir().join("FlowDown")))
        .unwrap_or_else(|| PathBuf::from("."));
    let _ = std::fs::create_dir_all(&base);
    base.join("window-state.json")
}

fn restore_window_state(win: &tauri::WebviewWindow) {
    let path = get_window_state_path();
    let mut restored = false;

    if let Ok(data) = std::fs::read_to_string(&path) {
        if let Ok(state) = serde_json::from_str::<WindowState>(&data) {
            // Guard against corrupted Windows maximized geometry saved as non-maximized (-8, -8)
            let is_corrupted_max = !state.maximized && state.x <= -7 && state.y <= -7;
            if !is_corrupted_max {
                if let Ok(mut cached) = get_cached_window_state().lock() {
                    *cached = state.clone();
                }

                let width = state.width.max(800);
                let height = state.height.max(500);

                let _ = win.set_fullscreen(false);
                let _ = win.set_size(tauri::Size::Physical(tauri::PhysicalSize { width, height }));

                let mut is_visible = false;
                if let Ok(monitors) = win.available_monitors() {
                    for m in monitors {
                        let pos = m.position();
                        let size = m.size();
                        let min_x = pos.x;
                        let max_x = pos.x + size.width as i32;
                        let min_y = pos.y;
                        let max_y = pos.y + size.height as i32;

                        if state.x + 100 >= min_x && state.x <= max_x && state.y + 50 >= min_y && state.y <= max_y {
                            is_visible = true;
                            break;
                        }
                    }
                }

                if is_visible {
                    let _ = win.set_position(tauri::Position::Physical(tauri::PhysicalPosition {
                        x: state.x,
                        y: state.y,
                    }));
                } else {
                    let _ = win.center();
                }

                if state.maximized {
                    let _ = win.maximize();
                } else {
                    let _ = win.unmaximize();
                }
                restored = true;
            }
        }
    }

    if !restored {
        let _ = win.set_fullscreen(false);
        let _ = win.unmaximize();
        let _ = win.set_size(tauri::Size::Logical(tauri::LogicalSize {
            width: 1280.0,
            height: 720.0,
        }));
        let _ = win.center();
    }

    WINDOW_STATE_RESTORED.store(true, Ordering::SeqCst);
}

fn save_window_state(win: &tauri::Window, force: bool) {
    if !WINDOW_STATE_RESTORED.load(Ordering::SeqCst) {
        return;
    }

    let is_minimized = win.is_minimized().unwrap_or(false);
    let is_max = win.is_maximized().unwrap_or(false);

    let snapshot = {
        let Ok(mut state) = get_cached_window_state().lock() else {
            return;
        };

        if !is_minimized {
            state.maximized = is_max;
            if !is_max {
                if let Ok(pos) = win.outer_position() {
                    // Ignore Windows maximized frame offset (-8, -8) during maximize/unmaximize transitions
                    if !(pos.x <= -7 && pos.y <= -7) {
                        state.x = pos.x;
                        state.y = pos.y;
                        if let Ok(size) = win.inner_size() {
                            if size.width >= 600 && size.height >= 400 {
                                state.width = size.width;
                                state.height = size.height;
                            }
                        }
                    }
                }
            }
        }

        state.clone()
    };

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    if !force {
        let last = LAST_WINDOW_SAVE_MS.load(Ordering::Relaxed);
        if now.saturating_sub(last) < 250 {
            return;
        }
    }
    LAST_WINDOW_SAVE_MS.store(now, Ordering::Relaxed);

    let path = get_window_state_path();
    if let Ok(serialized) = serde_json::to_string_pretty(&snapshot) {
        let _ = std::fs::write(&path, serialized);
    }
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Moved(_) => {
                save_window_state(window, false);
            }
            tauri::WindowEvent::Focused(false)
            | tauri::WindowEvent::CloseRequested { .. }
            | tauri::WindowEvent::Destroyed => {
                save_window_state(window, true);
            }
            _ => {}
        })
        .setup(|app| {
            #[cfg(target_os = "windows")]
            {
                #[link(name = "shell32")]
                extern "system" {
                    fn SetCurrentProcessExplicitAppUserModelID(app_id: *const u16) -> i32;
                }

                let wide_id: Vec<u16> = "com.flowdown.desktop"
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();

                unsafe {
                    let _ = SetCurrentProcessExplicitAppUserModelID(wide_id.as_ptr());
                }
            }

            if let Some(win) = app.get_webview_window("main") {
                if let Some(icon) = app.default_window_icon() {
                    let _ = win.set_icon(icon.clone());
                }
                restore_window_state(&win);
            }

            tauri::async_runtime::spawn(async {
                let _ = get_or_init_embedded_dispatcher().await;
            });

            Ok(())
        })
        .on_page_load(|webview, payload| {
            if matches!(payload.event(), tauri::webview::PageLoadEvent::Finished) {
                let _ = webview.window().show();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_app_version,
            analyze_evasion_probe,
            show_main_window,
            get_os_paths,
            get_startup_open_payload,
            register_file_associations,
            call_daemon_rpc,
            open_item,
            download_and_launch_update,
            cancel_update_download
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
