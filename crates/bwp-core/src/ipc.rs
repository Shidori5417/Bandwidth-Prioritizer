//! Inter-Process Communication (IPC) Abstractions
//!
//! Provides a secure, platform-native transport layer wrapped in length-prefixed JSON framing.
//! Uses Named Pipes on Windows (ACLed) and Unix Sockets on Linux (chmod 600).

use crate::types::ThrottleState;
use serde::{Deserialize, Serialize};
use std::io::{Error, ErrorKind, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

// ─── IPC Protocol Types ─────────────────────────────────────────────

/// Commands sent from the CLI `bwp-cli` to the daemon `bwp-engine`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcCommand {
    /// Request current engine status.
    Status,
    /// Apply a specific throttle profile manually.
    ApplyProfile(String),
    /// Add an application to the priority whitelist.
    AddApp(String),
    /// Remove an application from the priority whitelist.
    RemoveApp(String),
    /// Shut down the bandwidth prioritizer engine.
    Stop,
}

/// Responses sent from `bwp-engine` back to `bwp-cli`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcResponse {
    /// Operation successfully applied.
    Ok,
    /// An error occurred during processing.
    Error(String),
    /// Current engine state payload.
    StatusPayload {
        /// Current state mode (Normal/PriorityMode).
        state: ThrottleState,
        /// Name of the active profile (if any).
        active_profile: Option<String>,
        /// Number of throttled limits currently enforced.
        throttled_pids_count: usize,
        /// Number of detected priority (whitelisted) pids running.
        priority_pids_count: usize,
        /// Enforced limit across throttled processes in Kbps.
        current_limit_kbps: u64,
        /// Throttled applications list: (App Name, PID, Limit in Kbps)
        throttled_apps: Vec<(std::sync::Arc<str>, u32, u64)>,
        /// Recent engine events for the TUI log
        recent_events: Vec<String>,
    },
}

// ─── Framing Protocol ───────────────────────────────────────────────

/// A length-prefixed JSON frame connection wrapping any AsyncRead/Write stream.
pub struct IpcConnection<S> {
    stream: S,
}

impl<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin> IpcConnection<S> {
    /// Wraps a connected stream (named pipe or Unix socket) in a framed IPC connection.
    pub fn new(stream: S) -> Self {
        Self { stream }
    }

    /// Generic un-framed read logic.
    async fn recv_payload<T: serde::de::DeserializeOwned>(&mut self) -> Result<Option<T>> {
        let len = match self.stream.read_u32_le().await {
            Ok(len) => len,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        };

        if len > 10 * 1024 * 1024 {
            // Guard against massive payloads
            return Err(Error::new(ErrorKind::InvalidData, "IPC payload too large"));
        }

        let mut buf = vec![0u8; len as usize];
        let _ = self.stream.read_exact(&mut buf).await?;

        let msg =
            serde_json::from_slice(&buf).map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
        Ok(Some(msg))
    }

    /// Generic length-prefixed write logic.
    async fn send_payload<T: Serialize>(&mut self, msg: &T) -> Result<()> {
        let payload = serde_json::to_vec(msg).map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
        self.stream.write_u32_le(payload.len() as u32).await?;
        self.stream.write_all(&payload).await?;
        self.stream.flush().await?;
        Ok(())
    }

    /// For the ENGINE: Receive a command.
    pub async fn recv_command(&mut self) -> Result<Option<IpcCommand>> {
        self.recv_payload().await
    }

    /// For the ENGINE: Send a response.
    pub async fn send_response(&mut self, resp: &IpcResponse) -> Result<()> {
        self.send_payload(resp).await
    }

    /// For the CLI: Send a command.
    pub async fn send_command(&mut self, cmd: &IpcCommand) -> Result<()> {
        self.send_payload(cmd).await
    }

    /// For the CLI: Wait for a response.
    pub async fn recv_response(&mut self) -> Result<Option<IpcResponse>> {
        self.recv_payload().await
    }
}

// ─── Platform-Specific Transport Interfaces ─────────────────────────

#[cfg(target_os = "windows")]
/// Named pipe transport (Windows).
pub mod windows {
    use super::*;
    use ::windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree};
    #[cfg(test)]
    use ::windows::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;
    use ::windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
        SE_KERNEL_OBJECT,
    };
    #[cfg(test)]
    use ::windows::Win32::Security::DACL_SECURITY_INFORMATION;
    use ::windows::Win32::Security::{
        GetTokenInformation, IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        PSID, SECURITY_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
        WinBuiltinAdministratorsSid, WinLocalSystemSid,
    };
    use ::windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use ::windows::core::PCWSTR;
    #[cfg(test)]
    use ::windows::core::PWSTR;
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };

    // Windows constants for named pipe
    /// Name of the engine named pipe.
    pub const PIPE_NAME: &str = r"\\.\pipe\BandwidthPrioritizerIpc";

    /// Protected DACL SDDL granting full control exclusively to `LocalSystem` (`SY`)
    /// and `BUILTIN\Administrators` (`BA`).
    ///
    /// By default, `CreateNamedPipeW` with a `NULL` security descriptor grants read
    /// access to `Everyone` and `Anonymous`. Applying this protected DACL (`D:P`)
    /// removes inherited ACEs and denies all non-administrative accounts.
    pub const PIPE_SECURITY_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)";

    /// RAII guard for a Windows `SECURITY_DESCRIPTOR` allocated via `LocalAlloc`
    /// (e.g. `ConvertStringSecurityDescriptorToSecurityDescriptorW` or `GetSecurityInfo`).
    struct OwnedSecurityDescriptor(PSECURITY_DESCRIPTOR);

    impl OwnedSecurityDescriptor {
        fn from_sddl(sddl: &str) -> Result<Self> {
            let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
            let mut sd = PSECURITY_DESCRIPTOR::default();
            // SAFETY: `wide` is NUL-terminated UTF-16 and `sd` is a valid out-pointer.
            // On success, Windows allocates the descriptor with `LocalAlloc`, which
            // `OwnedSecurityDescriptor::drop` releases via `LocalFree`.
            #[allow(unsafe_code)]
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(wide.as_ptr()),
                    SDDL_REVISION_1,
                    &mut sd,
                    None,
                )
            }
            .map_err(|e| Error::other(format!("failed to parse pipe SDDL: {e}")))?;
            Ok(Self(sd))
        }

        fn as_security_attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0.0,
                bInheritHandle: false.into(),
            }
        }

        /// Formats the DACL portion of this security descriptor back into SDDL.
        #[cfg(test)]
        fn dacl_to_sddl(&self) -> Result<String> {
            let mut raw = PWSTR::null();
            // SAFETY: `self.0` is a valid security descriptor owned by `self`.
            // `raw` is freed via `LocalFree` immediately after conversion.
            #[allow(unsafe_code)]
            unsafe {
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    self.0,
                    SDDL_REVISION_1,
                    DACL_SECURITY_INFORMATION,
                    &mut raw,
                    None,
                )
            }
            .map_err(|e| Error::other(format!("failed to format security descriptor: {e}")))?;

            #[allow(unsafe_code)]
            let sddl = unsafe {
                let text = raw
                    .to_string()
                    .map_err(|e| Error::other(format!("invalid UTF-16 in SDDL: {e}")));
                let _ = LocalFree(Some(HLOCAL(raw.0.cast::<c_void>())));
                text
            }?;
            Ok(sddl)
        }
    }

    impl Drop for OwnedSecurityDescriptor {
        fn drop(&mut self) {
            if !self.0.0.is_null() {
                // SAFETY: `self.0` was allocated by Windows via `LocalAlloc` and has not been freed.
                #[allow(unsafe_code)]
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0.0)));
                }
            }
        }
    }

    /// Returns `true` if the current process is running with an elevated token.
    pub fn is_elevated() -> Result<bool> {
        let mut token = HANDLE::default();
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle that does not need closing;
        // `token` is closed before returning.
        #[allow(unsafe_code)]
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
            .map_err(|e| Error::other(format!("OpenProcessToken failed: {e}")))?;

        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut returned_len = 0u32;
        // SAFETY: `token` is a valid `TOKEN_QUERY` handle and `elevation` has the exact
        // size required for `TokenElevation`.
        #[allow(unsafe_code)]
        let query_res = unsafe {
            let res = GetTokenInformation(
                token,
                TokenElevation,
                Some(std::ptr::from_mut(&mut elevation).cast::<c_void>()),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned_len,
            );
            let _ = CloseHandle(token);
            res
        };
        query_res.map_err(|e| Error::other(format!("GetTokenInformation failed: {e}")))?;
        Ok(elevation.TokenIsElevated != 0)
    }

    /// Verifies that the named pipe referenced by `raw_handle` is owned by either
    /// `NT AUTHORITY\SYSTEM` or `BUILTIN\Administrators`.
    ///
    /// Because any unprivileged local user can create a named pipe in `\\.\pipe\` when
    /// the engine is not running, the client checks the pipe owner after opening to
    /// refuse connecting to a spoofed pipe squatted by a non-administrator.
    pub(crate) fn verify_pipe_owner(raw_handle: *mut c_void) -> Result<()> {
        let mut owner_sid = PSID::default();
        let mut sd = PSECURITY_DESCRIPTOR::default();

        // SAFETY: `raw_handle` is an open named pipe handle with `READ_CONTROL` (included
        // in `GENERIC_READ`). `sd` is immediately wrapped in `OwnedSecurityDescriptor` so
        // `LocalFree` always runs.
        #[allow(unsafe_code)]
        let err = unsafe {
            GetSecurityInfo(
                HANDLE(raw_handle),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(&mut owner_sid),
                None,
                None,
                None,
                Some(&mut sd),
            )
        };
        let _sd_guard = OwnedSecurityDescriptor(sd);

        if err != ERROR_SUCCESS {
            return Err(Error::from_raw_os_error(err.0 as i32));
        }

        // SAFETY: `owner_sid` points inside `_sd_guard` which remains alive for both checks.
        #[allow(unsafe_code)]
        let trusted = unsafe {
            !owner_sid.0.is_null()
                && (IsWellKnownSid(owner_sid, WinLocalSystemSid).as_bool()
                    || IsWellKnownSid(owner_sid, WinBuiltinAdministratorsSid).as_bool())
        };

        if !trusted {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "IPC named pipe is not owned by SYSTEM or Administrators",
            ));
        }

        Ok(())
    }

    /// Creates a Windows named pipe server instance with the given SDDL DACL and
    /// `PIPE_REJECT_REMOTE_CLIENTS` enabled.
    pub(crate) fn create_pipe_instance(
        pipe_name: &str,
        first_instance: bool,
        sddl: &str,
    ) -> Result<NamedPipeServer> {
        let sd = OwnedSecurityDescriptor::from_sddl(sddl)?;
        let mut sa = sd.as_security_attributes();
        let mut options = ServerOptions::new();
        let _ = options
            .first_pipe_instance(first_instance)
            .reject_remote_clients(true);

        // SAFETY: `sa` points to a valid `SECURITY_ATTRIBUTES` referencing `sd`, which
        // stays alive for the duration of `CreateNamedPipeW`.
        #[allow(unsafe_code)]
        unsafe {
            options.create_with_security_attributes_raw(
                pipe_name,
                std::ptr::from_mut(&mut sa).cast::<c_void>(),
            )
        }
    }

    /// Connects to `pipe_name` and verifies that the pipe is owned by `SYSTEM` or
    /// `Administrators`.
    pub(crate) fn connect_verified_client(
        pipe_name: &str,
    ) -> Result<IpcConnection<NamedPipeClient>> {
        let client = ClientOptions::new().open(pipe_name)?;
        verify_pipe_owner(client.as_raw_handle())?;
        Ok(IpcConnection::new(client))
    }

    /// CLI connects to the running engine using Named Pipes after verifying the pipe owner
    /// is `SYSTEM` or `Administrators`.
    pub async fn connect_client() -> Result<IpcConnection<NamedPipeClient>> {
        connect_verified_client(PIPE_NAME)
    }

    /// Engine binds the first Named Pipe Server instance for incoming IPC connections.
    ///
    /// Windows named pipes live in NPFS (`\\.\pipe\...`), not the `Global\` kernel
    /// namespace, so `first_pipe_instance(true)` alone only prevents duplicate server
    /// instances while the pipe exists — it does not restrict creation or access to
    /// administrators. To enforce admin-only local access, this attaches an explicit
    /// protected DACL ([`PIPE_SECURITY_SDDL`]: `SYSTEM` and `Administrators` only,
    /// removing the default `Everyone`/`Anonymous` read ACEs) and enables
    /// `PIPE_REJECT_REMOTE_CLIENTS`.
    pub fn bind_server() -> Result<NamedPipeServer> {
        create_pipe_instance(PIPE_NAME, true, PIPE_SECURITY_SDDL)
    }

    /// Binds the next sequentially accepted named pipe connection instance with
    /// `PIPE_REJECT_REMOTE_CLIENTS` and the same [`PIPE_SECURITY_SDDL`] descriptor.
    pub fn loop_server() -> Result<NamedPipeServer> {
        create_pipe_instance(PIPE_NAME, false, PIPE_SECURITY_SDDL)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static PIPE_SEQ: AtomicUsize = AtomicUsize::new(0);

        fn unique_pipe_name(tag: &str) -> String {
            let seq = PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
            format!(r"\\.\pipe\bwp_test_{tag}_{}_{}", std::process::id(), seq)
        }

        #[test]
        fn pipe_sddl_restricts_access_to_system_and_administrators_only() {
            let sd = OwnedSecurityDescriptor::from_sddl(PIPE_SECURITY_SDDL)
                .expect("PIPE_SECURITY_SDDL must parse");
            let formatted = sd.dacl_to_sddl().expect("DACL must format back to SDDL");

            assert!(
                formatted.starts_with("D:P"),
                "expected protected DACL, got {formatted}"
            );
            assert!(
                formatted.contains("(A;;GA;;;SY)"),
                "missing SYSTEM ACE in {formatted}"
            );
            assert!(
                formatted.contains("(A;;GA;;;BA)"),
                "missing Administrators ACE in {formatted}"
            );
            assert!(
                !formatted.contains(";;;WD)"),
                "Everyone (WD) must not have access: {formatted}"
            );
            assert!(
                !formatted.contains(";;;AN)"),
                "Anonymous (AN) must not have access: {formatted}"
            );
        }

        #[tokio::test]
        async fn first_pipe_instance_rejects_second_first_instance_bind() {
            let name = unique_pipe_name("dup");
            let _first = create_pipe_instance(&name, true, PIPE_SECURITY_SDDL).expect("first bind");
            let err = create_pipe_instance(&name, true, PIPE_SECURITY_SDDL)
                .expect_err("duplicate first_pipe_instance must fail");
            assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        }

        #[tokio::test]
        async fn pipe_dacl_is_applied_on_kernel_object() {
            let name = unique_pipe_name("dacl");
            let server = create_pipe_instance(&name, true, PIPE_SECURITY_SDDL).expect("bind pipe");

            let mut sd = PSECURITY_DESCRIPTOR::default();
            // SAFETY: `server` holds a valid named pipe handle; `sd` is immediately owned.
            #[allow(unsafe_code)]
            let err = unsafe {
                GetSecurityInfo(
                    HANDLE(server.as_raw_handle()),
                    SE_KERNEL_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    None,
                    None,
                    Some(&mut sd),
                )
            };
            let guard = OwnedSecurityDescriptor(sd);
            assert_eq!(err, ERROR_SUCCESS);

            let formatted = guard.dacl_to_sddl().expect("format kernel DACL");
            assert!(
                formatted.contains("SY"),
                "kernel DACL missing SY: {formatted}"
            );
            assert!(
                formatted.contains("BA"),
                "kernel DACL missing BA: {formatted}"
            );
            assert!(
                !formatted.contains("WD"),
                "kernel DACL must not grant Everyone: {formatted}"
            );
            assert!(
                !formatted.contains("AN"),
                "kernel DACL must not grant Anonymous: {formatted}"
            );
        }

        #[tokio::test]
        async fn admin_pipe_enforcement_and_framing_round_trip() {
            let elevated = is_elevated().expect("query token elevation");

            if elevated {
                let name = unique_pipe_name("elevated");
                let server1 =
                    create_pipe_instance(&name, true, PIPE_SECURITY_SDDL).expect("bind first");
                let _server2 =
                    create_pipe_instance(&name, false, PIPE_SECURITY_SDDL).expect("bind next");

                let server_task = tokio::spawn(async move {
                    server1.connect().await.expect("accept client");
                    let mut conn = IpcConnection::new(server1);
                    let cmd = conn.recv_command().await.expect("recv").expect("some cmd");
                    assert!(matches!(cmd, IpcCommand::Status));
                    conn.send_response(&IpcResponse::Ok).await.expect("send ok");
                });

                let mut client =
                    connect_verified_client(&name).expect("elevated client must pass owner check");
                client
                    .send_command(&IpcCommand::Status)
                    .await
                    .expect("send status");
                let resp = client
                    .recv_response()
                    .await
                    .expect("recv")
                    .expect("some resp");
                assert!(matches!(resp, IpcResponse::Ok));
                server_task.await.expect("server task");
            } else {
                // Non-elevated process: connecting to an admin-only pipe must be denied by DACL.
                let admin_pipe = unique_pipe_name("denied");
                let _server = create_pipe_instance(&admin_pipe, true, PIPE_SECURITY_SDDL)
                    .expect("create admin-only pipe");
                let err = match ClientOptions::new().open(&admin_pipe) {
                    Ok(_) => panic!("non-elevated client must be denied access to admin-only pipe"),
                    Err(e) => e,
                };
                assert_eq!(err.kind(), ErrorKind::PermissionDenied);

                // Non-elevated process squatting on a permissive pipe must be rejected by
                // `connect_verified_client`'s owner check.
                let spoofed_pipe = unique_pipe_name("spoofed");
                let _spoof = ServerOptions::new()
                    .first_pipe_instance(true)
                    .reject_remote_clients(true)
                    .create(&spoofed_pipe)
                    .expect("create default-DACL pipe as standard user");
                let err = match connect_verified_client(&spoofed_pipe) {
                    Ok(_) => panic!("client must reject pipe owned by non-admin user"),
                    Err(e) => e,
                };
                assert_eq!(err.kind(), ErrorKind::PermissionDenied);

                // Verify framed IPC + second-instance `loop_server` pattern with a user-accessible
                // test pipe so framing is also exercised when running tests unelevated.
                let framing_pipe = unique_pipe_name("framing");
                let server1 = ServerOptions::new()
                    .first_pipe_instance(true)
                    .reject_remote_clients(true)
                    .create(&framing_pipe)
                    .expect("create framing pipe 1");
                let _server2 = ServerOptions::new()
                    .reject_remote_clients(true)
                    .create(&framing_pipe)
                    .expect("create framing pipe 2");

                let server_task = tokio::spawn(async move {
                    server1.connect().await.expect("accept client");
                    let mut conn = IpcConnection::new(server1);
                    let cmd = conn.recv_command().await.expect("recv").expect("some cmd");
                    assert!(matches!(cmd, IpcCommand::Status));
                    conn.send_response(&IpcResponse::Ok).await.expect("send ok");
                });

                let client = ClientOptions::new()
                    .open(&framing_pipe)
                    .expect("open framing pipe");
                let mut client = IpcConnection::new(client);
                client
                    .send_command(&IpcCommand::Status)
                    .await
                    .expect("send status");
                let resp = client
                    .recv_response()
                    .await
                    .expect("recv")
                    .expect("some resp");
                assert!(matches!(resp, IpcResponse::Ok));
                server_task.await.expect("server task");
            }
        }
    }
}

#[cfg(target_os = "linux")]
/// Unix domain socket transport (Linux).
pub mod linux {
    use super::*;
    use tokio::net::{UnixListener, UnixStream};

    // Unix Socket path
    /// Path of the engine socket.
    pub const SOCKET_PATH: &str = "/var/run/bwp.sock";

    /// CLI connects to the running engine through the Unix socket.
    pub async fn connect_client() -> Result<IpcConnection<UnixStream>> {
        let stream = UnixStream::connect(SOCKET_PATH).await?;
        Ok(IpcConnection::new(stream))
    }

    /// Engine binds the Unix socket for incoming IPC connections.
    pub fn bind_server() -> Result<UnixListener> {
        let _ = std::fs::remove_file(SOCKET_PATH);

        // Bind the socket inside a private temporary directory, then rename it into place.
        // `umask` affects the whole process (thread-unsafe), so a private directory is preferred.
        // The PID makes the path unpredictable, and `create_private_dir` refuses to reuse
        // anything already at that path (including a planted symlink).
        let temp_dir_path = format!("/var/run/bwp_sock_{}", std::process::id());
        let _ = std::fs::remove_dir_all(&temp_dir_path);
        create_private_dir(&temp_dir_path)?;

        use std::os::unix::fs::PermissionsExt;

        let temp_socket_path = format!("{}/bwp.sock", temp_dir_path);

        // Bind the socket inside the secure directory
        let listener = UnixListener::bind(&temp_socket_path)?;

        // Explicitly set socket permissions to 600
        let mut sock_perms = std::fs::metadata(&temp_socket_path)?.permissions();
        sock_perms.set_mode(0o600);
        std::fs::set_permissions(&temp_socket_path, sock_perms)?;

        // Atomically move the socket to its final destination
        std::fs::rename(&temp_socket_path, SOCKET_PATH)?;

        // Cleanup the temporary directory
        let _ = std::fs::remove_dir(&temp_dir_path);

        Ok(listener)
    }

    /// Creates `path` as a new directory with mode 0700 in a single step.
    ///
    /// Unlike `create_dir_all` followed by `set_permissions`, this never leaves the
    /// directory world-accessible, and it fails with `AlreadyExists` if anything,
    /// such as a symlink planted by another user, already occupies the path.
    pub(crate) fn create_private_dir(path: &str) -> Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(path)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::linux::create_private_dir;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn private_dir_is_created_with_mode_0700() {
        let path = format!("/tmp/bwp_test_sock_{}", std::process::id());
        let _ = fs::remove_dir_all(&path);

        create_private_dir(&path).expect("directory should be created");

        let metadata = fs::metadata(&path).unwrap();
        assert!(metadata.is_dir());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700);

        fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn private_dir_refuses_existing_symlink() {
        let target = format!("/tmp/bwp_test_target_{}", std::process::id());
        let link = format!("/tmp/bwp_test_link_{}", std::process::id());
        let _ = fs::remove_dir_all(&target);
        let _ = fs::remove_file(&link);

        fs::create_dir_all(&target).unwrap();
        symlink(&target, &link).unwrap();

        let err = create_private_dir(&link).expect_err("symlink must not be reused");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

        let _ = fs::remove_dir_all(&target);
        let _ = fs::remove_file(&link);
    }
}
