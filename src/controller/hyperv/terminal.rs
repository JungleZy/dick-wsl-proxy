//! Hyper-V socket endpoints and the session-scoped OpenSSH ProxyCommand.
//! No TCP listener, delegated credentials, or shell command reaches a guest.
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::{
    io::{self, Read, Write},
    net::{Shutdown, TcpStream},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
    sync::Arc,
    thread,
    time::Duration,
};
use uuid::Uuid;
use windows_sys::Win32::{
    Foundation::{
        ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE,
        LocalFree,
    },
    Networking::WinSock::AF_HYPERV,
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_WRITE_DATA,
        OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_SQOS_PRESENT, WriteFile,
    },
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_REJECT_REMOTE_CLIENTS,
            WaitNamedPipeW,
        },
        Threading::CreateEventW,
    },
};

const CHILDREN: Uuid = Uuid::from_u128(0x90db8b89_0d35_4f79_8ce9_49ea0ac8b7cd);
fn address(id: Uuid, port: u32) -> io::Result<SockAddr> {
    let svc = Uuid::from_fields(
        port,
        0xfacb,
        0x11e6,
        &[0xbd, 0x58, 0x64, 0, 0x6a, 0x79, 0x86, 0xd3],
    );
    let mut raw = [0u8; 36];
    raw[..2].copy_from_slice(&AF_HYPERV.to_ne_bytes());
    raw[4..20].copy_from_slice(&id.to_bytes_le());
    raw[20..].copy_from_slice(&svc.to_bytes_le());
    // SAFETY: SOCKADDR_HV contains family, reserved, VM GUID, service GUID.
    unsafe {
        SockAddr::try_init(|p, n| {
            ptr::copy_nonoverlapping(raw.as_ptr(), p.cast(), raw.len());
            *n = 36;
            Ok(())
        })
        .map(|(_, a)| a)
    }
}
fn socket() -> io::Result<Socket> {
    Socket::new(
        Domain::from(AF_HYPERV as i32),
        Type::STREAM,
        Some(Protocol::from(1)),
    )
}
pub(super) fn listen(port: u32) -> io::Result<Socket> {
    let s = socket()?;
    s.bind(&address(CHILDREN, port)?)?;
    s.listen(2)?;
    s.set_nonblocking(true)?;
    Ok(s)
}
fn matches_peer(peer: &SockAddr, id: Uuid) -> bool {
    // SAFETY: length and family are checked before reading the VM GUID.
    peer.family() == AF_HYPERV
        && peer.len() >= 36
        && unsafe { std::slice::from_raw_parts(peer.as_ptr().cast::<u8>().add(4), 16) }
            == id.to_bytes_le()
}
pub(super) fn accept(listener: &Socket, id: Uuid) -> io::Result<Option<TcpStream>> {
    match listener.accept() {
        Ok((s, peer)) if matches_peer(&peer, id) => {
            s.set_nonblocking(false)?;
            s.set_read_timeout(Some(Duration::from_secs(10)))?;
            s.set_write_timeout(Some(Duration::from_secs(10)))?;
            Ok(Some(s.into()))
        }
        Ok(_) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            thread::sleep(Duration::from_millis(100));
            Ok(None)
        }
        Err(e) => Err(e),
    }
}
fn name(vm: Uuid, run: &str) -> Vec<u16> {
    format!(r"\\.\pipe\WSLProxyLab-HyperV-{vm}-{run}")
        .encode_utf16()
        .chain([0])
        .collect()
}
fn own(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: callers only pass newly-created kernel handles.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

struct Pipe(OwnedHandle);
impl Pipe {
    fn server(path: &[u16], sid: &str, first: bool) -> io::Result<Self> {
        let acl: Vec<_> = format!("D:P(D;;GA;;;NU)(A;;0x12008b;;;{sid})(A;;GA;;;BA)")
            .encode_utf16()
            .chain([0])
            .collect();
        let mut attr = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as _,
            ..Default::default()
        };
        // SAFETY: path and descriptor strings are terminated, and Windows
        // copies the converted descriptor during CreateNamedPipeW.
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                acl.as_ptr(),
                SDDL_REVISION_1,
                &mut attr.lpSecurityDescriptor,
                ptr::null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let flags = PIPE_ACCESS_DUPLEX
                | FILE_FLAG_OVERLAPPED
                | if first {
                    FILE_FLAG_FIRST_PIPE_INSTANCE
                } else {
                    0
                };
            let pipe = own(CreateNamedPipeW(
                path.as_ptr(),
                flags,
                PIPE_REJECT_REMOTE_CLIENTS,
                18,
                65536,
                65536,
                0,
                &attr,
            ));
            LocalFree(attr.lpSecurityDescriptor);
            pipe.map(Self)
        }
    }
    // Each direction has its own event. Wait for completion before either
    // the OVERLAPPED structure or its borrowed buffer can leave scope.
    fn transfer(&self, call: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32) -> io::Result<usize> {
        let event = own(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })?;
        let mut op = OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..Default::default()
        };
        let handle = self.0.as_raw_handle();
        if call(handle, &mut op) == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(e);
            }
        }
        let mut n = 0;
        if unsafe { GetOverlappedResult(handle, &op, &mut n, 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n as usize)
    }
    fn connect(&self) -> io::Result<()> {
        match self.transfer(|h, op| unsafe { ConnectNamedPipe(h, op) }) {
            Ok(_) => Ok(()),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) => Ok(()),
            Err(e) => Err(e),
        }
    }
    fn upload(&self, mut input: impl Read) -> io::Result<()> {
        let mut b = [0; 16384];
        loop {
            let n = input.read(&mut b)?;
            if n == 0 {
                return Ok(());
            }
            if self.transfer(|h, op| unsafe {
                WriteFile(h, b.as_ptr(), n as u32, ptr::null_mut(), op)
            })? != n
            {
                return Err(io::ErrorKind::WriteZero.into());
            }
        }
    }
    fn download(&self, mut output: impl Write) -> io::Result<()> {
        let mut b = [0; 16384];
        loop {
            let n = self.transfer(|h, op| unsafe {
                ReadFile(h, b.as_mut_ptr(), b.len() as _, ptr::null_mut(), op)
            })?;
            if n == 0 {
                return Ok(());
            }
            output.write_all(&b[..n])?;
            output.flush()?;
        }
    }
}

fn forward(client: Arc<Pipe>, vm: Uuid) -> io::Result<()> {
    let s = socket()?;
    s.connect_timeout(&address(vm, 0xb698)?, Duration::from_secs(8))?;
    let mut outbound = TcpStream::from(s);
    let inbound = outbound.try_clone()?;
    let other = client.clone();
    thread::spawn(move || {
        let _ = other.upload(&inbound);
        let _ = inbound.shutdown(Shutdown::Both);
        unsafe { DisconnectNamedPipe(other.0.as_raw_handle()) };
    });
    let _ = client.download(&mut outbound);
    let _ = outbound.shutdown(Shutdown::Both);
    unsafe { DisconnectNamedPipe(client.0.as_raw_handle()) };
    Ok(())
}
pub(super) fn relay(
    vm: Uuid,
    run: &str,
    owner: &OwnedHandle,
) -> io::Result<thread::JoinHandle<()>> {
    let path = name(vm, run);
    let sid = wsl_proxyctl::ipc::process_sid(owner)?;
    let mut next = Pipe::server(&path, &sid, true)?;
    thread::Builder::new()
        .name("vm-terminal".into())
        .spawn(move || {
            let sessions = Arc::new(());
            loop {
                if next.connect().is_err() {
                    return;
                }
                let client = Arc::new(next);
                let Ok(listener) = Pipe::server(&path, &sid, false) else {
                    return;
                };
                next = listener;
                // Reserve a listener even if all 16 clients are busy.
                if Arc::strong_count(&sessions) > 16 {
                    continue;
                }
                let slot = sessions.clone();
                thread::spawn(move || {
                    let _ = forward(client, vm);
                    drop(slot);
                });
            }
        })
}

fn client(vm: Uuid, run: &str) -> io::Result<Arc<Pipe>> {
    let path = name(vm, run);
    // SAFETY: local name is terminated, SECURITY_ANONYMOUS is zero.
    let pipe = unsafe {
        if WaitNamedPipeW(path.as_ptr(), 5000) == 0 {
            return Err(io::Error::last_os_error());
        }
        Arc::new(Pipe(own(CreateFileW(
            path.as_ptr(),
            GENERIC_READ | FILE_WRITE_DATA,
            0,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT,
            ptr::null_mut(),
        ))?))
    };
    Ok(pipe)
}

pub(super) fn proxy(vm: Uuid, run: &str) -> io::Result<()> {
    let pipe = client(vm, run)?;
    let other = pipe.clone();
    thread::spawn(move || {
        let _ = other.upload(io::stdin().lock());
        unsafe { CancelIoEx(other.0.as_raw_handle(), ptr::null()) };
    });
    match pipe.download(io::stdout().lock()) {
        Err(e) if matches!(e.raw_os_error(), Some(109 | 232 | 233 | 995)) => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires the Windows Hyper-V socket provider"]
    fn private_socket_bind_does_not_need_a_guest() {
        let id = Uuid::new_v4();
        let port = (id.as_u128() as u32 & 0x3fffffff) | 0x40000000;
        let listener = listen(port).unwrap();
        assert!(accept(&listener, id).unwrap().is_none());
    }
    #[test]
    fn terminal_pipe_roundtrips_bytes_for_the_owner() {
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let owner =
            own(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, std::process::id()) })
                .unwrap();
        let sid = wsl_proxyctl::ipc::process_sid(&owner).unwrap();
        let id = Uuid::new_v4();
        let run = "123456abcdef";
        let server = Pipe::server(&name(id, run), &sid, true).unwrap();
        let client = client(id, run).unwrap();
        server.connect().unwrap();
        let bytes = [0u8, 0xff, b'\r', b'\n', 0x1a];
        for (tx, rx) in [(&server, client.as_ref()), (client.as_ref(), &server)] {
            tx.upload(&bytes[..]).unwrap();
            let mut out = [0u8; 5];
            let n = rx
                .transfer(|h, op| unsafe { ReadFile(h, out.as_mut_ptr(), 5, ptr::null_mut(), op) })
                .unwrap();
            assert_eq!(n, bytes.len());
            assert_eq!(out, bytes);
        }
    }
    #[test]
    fn socket_guid_encoding_matches_vsock_and_filters_wrong_peers() {
        let a = address(CHILDREN, 0xb694).unwrap();
        assert!(matches_peer(&a, CHILDREN));
        assert!(!matches_peer(&a, Uuid::new_v4()));
        assert_eq!(
            unsafe { std::slice::from_raw_parts(a.as_ptr().cast::<u8>().add(20), 16) },
            [
                0x94, 0xb6, 0, 0, 0xcb, 0xfa, 0xe6, 0x11, 0xbd, 0x58, 0x64, 0, 0x6a, 0x79, 0x86,
                0xd3
            ]
        );
    }
}
