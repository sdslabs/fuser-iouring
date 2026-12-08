use crate::ll::fuse_abi::*;
use crate::{FileSystem, Request};
use io_uring::{opcode, squeue, types, IoUring};
use std::collections::HashMap;
use std::ffi::CStr;
use std::io;
use std::mem;
use std::os::unix::io::RawFd;
use std::slice;
use tracing::{error, info, warn};

const MAX_WRITE_SIZE: u32 = 1024 * 1024;
const FUSE_BUFFER_SIZE: usize = (MAX_WRITE_SIZE as usize) + 4096;

const TAG_SHIFT: u32 = 56;
const ID_MASK: u64 = (1 << TAG_SHIFT) - 1;

const TAG_READ: u64 = 1 << TAG_SHIFT;
const TAG_WRITE: u64 = 2 << TAG_SHIFT;
#[allow(dead_code)]
const TAG_WAKE: u64 = 3 << TAG_SHIFT;

#[inline]
fn encode_user_data(tag: u64, id: u64) -> u64 {
    tag | (id & ID_MASK)
}

#[inline]
fn decode_user_data(user_data: u64) -> (u64, u64) {
    (user_data & !ID_MASK, user_data & ID_MASK)
}

struct InFlightWrite {
    _buf: Vec<u8>,
    opcode: u32,
    unique: u64,
    len: usize,
}

struct TransportState {
    fuse_fd: RawFd,
    next_write_id: u64,
    in_flight_writes: HashMap<u64, InFlightWrite>,
}

impl TransportState {
    fn new(fuse_fd: RawFd) -> Self {
        Self {
            fuse_fd,
            next_write_id: 1,
            in_flight_writes: HashMap::new(),
        }
    }

    fn push_sqe(&self, ring: &mut IoUring, sqe: squeue::Entry) -> io::Result<()> {
        if ring.submission().is_full() {
            ring.submit()?;
        }
        unsafe {
            ring.submission()
                .push(&sqe)
                .map_err(|_| io::Error::other("io_uring submission queue full"))?;
        }
        Ok(())
    }

    fn submit_packet(
        &mut self,
        ring: &mut IoUring,
        opcode: u32,
        unique: u64,
        packet: Vec<u8>,
    ) -> io::Result<()> {
        let write_id = self.next_write_id;
        self.next_write_id = self.next_write_id.wrapping_add(1) & ID_MASK;
        if self.next_write_id == 0 {
            self.next_write_id = 1;
        }

        let ptr = packet.as_ptr();
        let len = packet.len();

        // Keep outbound buffer alive until its TAG_WRITE CQE completes
        self.in_flight_writes.insert(
            write_id,
            InFlightWrite {
                _buf: packet,
                opcode,
                unique,
                len,
            },
        );

        let op = opcode::Write::new(types::Fd(self.fuse_fd), ptr, len as u32)
            .offset(-1i64 as u64)
            .build()
            .user_data(encode_user_data(TAG_WRITE, write_id));

        self.push_sqe(ring, op)
    }

    fn reply_ok<T: Sized>(
        &mut self,
        ring: &mut IoUring,
        opcode: u32,
        unique: u64,
        val: &T,
    ) -> io::Result<()> {
        if mem::size_of::<T>() == 0 {
            return self.reply_data(ring, opcode, unique, &[]);
        }
        let slice = unsafe {
            slice::from_raw_parts(val as *const T as *const u8, mem::size_of::<T>())
        };
        self.reply_data(ring, opcode, unique, slice)
    }

    fn reply_data(
        &mut self,
        ring: &mut IoUring,
        opcode: u32,
        unique: u64,
        data: &[u8],
    ) -> io::Result<()> {
        let out = FuseOutHeader {
            len: (mem::size_of::<FuseOutHeader>() + data.len()) as u32,
            error: 0,
            unique,
        };
        let hdr_slice = unsafe {
            slice::from_raw_parts(&out as *const _ as *const u8, mem::size_of::<FuseOutHeader>())
        };

        let mut vec = Vec::with_capacity(hdr_slice.len() + data.len());
        vec.extend_from_slice(hdr_slice);
        vec.extend_from_slice(data);

        self.submit_packet(ring, opcode, unique, vec)
    }

    fn reply_error(
        &mut self,
        ring: &mut IoUring,
        opcode: u32,
        unique: u64,
        err: i32,
    ) -> io::Result<()> {
        let code = err.abs();
        let valid_errno = if code == 0 || code >= 512 {
            warn!(
                "Invalid errno {} returned for opcode={} unique={}; clamping to EIO",
                err, opcode, unique
            );
            libc::EIO
        } else {
            code
        };

        let out = FuseOutHeader {
            len: mem::size_of::<FuseOutHeader>() as u32,
            error: -valid_errno,
            unique,
        };
        let hdr_slice = unsafe {
            slice::from_raw_parts(&out as *const _ as *const u8, mem::size_of::<FuseOutHeader>())
        };

        let mut vec = Vec::with_capacity(hdr_slice.len());
        vec.extend_from_slice(hdr_slice);

        self.submit_packet(ring, opcode, unique, vec)
    }
}

fn arm_read(
    state: &TransportState,
    ring: &mut IoUring,
    buf: &mut [u8],
    slot: u64,
) -> io::Result<()> {
    let read_op = opcode::Read::new(types::Fd(state.fuse_fd), buf.as_mut_ptr(), buf.len() as _)
        .offset(-1i64 as u64)
        .build()
        .user_data(encode_user_data(TAG_READ, slot));

    state.push_sqe(ring, read_op)
}

pub fn run_uring_loop<F: FileSystem>(fuse_fd: RawFd, fs: F) -> io::Result<()> {
    // Declare backing buffers before `ring` so `ring` drops first on exit
    let mut state = TransportState::new(fuse_fd);
    let mut buf = vec![0u8; FUSE_BUFFER_SIZE];
    let mut completed = Vec::with_capacity(64);
    let mut ring = IoUring::new(256)?;

    arm_read(&state, &mut ring, &mut buf, 0)?;
    info!("Entered io_uring event loop...");

    loop {
        match ring.submit_and_wait(1) {
            Ok(_) => {}
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }

        completed.clear();
        for cqe in ring.completion() {
            completed.push((cqe.user_data(), cqe.result()));
        }

        for (user_data, res) in completed.drain(..) {
            let (tag, id) = decode_user_data(user_data);

            match tag {
                TAG_READ => {
                    if res <= 0 {
                        if res == -libc::EINTR {
                            arm_read(&state, &mut ring, &mut buf, id)?;
                            continue;
                        }
                        if res == -libc::ENODEV || res == 0 {
                            info!("FUSE session terminated (unmounted gracefully).");
                        } else {
                            error!("Read error from FUSE device: {}", res);
                        }
                        return Ok(());
                    }

                    let bytes_read = res as usize;
                    if bytes_read >= mem::size_of::<FuseInHeader>() {
                        if let Err(e) =
                            dispatch_request(&fs, &mut state, &mut ring, &buf[..bytes_read])
                        {
                            error!("IO error queuing FUSE reply: {}", e);
                        }
                    }

                    arm_read(&state, &mut ring, &mut buf, id)?;
                }
                TAG_WRITE => {
                    if let Some(meta) = state.in_flight_writes.remove(&id) {
                        if res < 0 && res != -libc::ENOENT {
                            warn!(
                                "FUSE write completion error: {} (opcode={}, unique={}, len={})",
                                res, meta.opcode, meta.unique, meta.len
                            );
                        }
                    }
                }
                _ => {
                    warn!("Unexpected CQE user_data: {:#x}", user_data);
                }
            }
        }
    }
}

fn dispatch_request<F: FileSystem>(
    fs: &F,
    state: &mut TransportState,
    ring: &mut IoUring,
    buf: &[u8],
) -> io::Result<()> {
    let header = unsafe { &*(buf.as_ptr() as *const FuseInHeader) };
    let payload_ptr = unsafe { buf.as_ptr().add(mem::size_of::<FuseInHeader>()) };

    let req = Request {
        unique: header.unique,
        uid: header.uid,
        gid: header.gid,
        pid: header.pid,
    };

    match header.opcode {
        FUSE_INIT => {
            let arg = unsafe { *(payload_ptr as *const FuseInitIn) };
            match fs.init(&req, &arg) {
                Ok(entry) => state.reply_ok(ring, header.opcode, header.unique, &entry),
                Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
            }
        }
        FUSE_LOOKUP => {
            let name = unsafe { CStr::from_ptr(payload_ptr as *const i8) };
            match fs.lookup(&req, header.nodeid, name.to_bytes()) {
                Ok(entry) => state.reply_ok(ring, header.opcode, header.unique, &entry),
                Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
            }
        }
        FUSE_GETATTR => match fs.getattr(&req, header.nodeid) {
            Ok(out) => state.reply_ok(ring, header.opcode, header.unique, &out),
            Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
        },
        FUSE_SETATTR => {
            let arg = unsafe { *(payload_ptr as *const FuseSetAttrIn) };
            match fs.setattr(&req, header.nodeid, &arg) {
                Ok(out) => state.reply_ok(ring, header.opcode, header.unique, &out),
                Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
            }
        }
        FUSE_ACCESS => {
            let arg = unsafe { *(payload_ptr as *const FuseAccessIn) };
            match fs.access(&req, header.nodeid, arg.mask) {
                Ok(_) => state.reply_ok(ring, header.opcode, header.unique, &()),
                Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
            }
        }
        FUSE_OPEN => match fs.open(&req, header.nodeid, 0) {
            Ok(out) => state.reply_ok(ring, header.opcode, header.unique, &out),
            Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
        },
        FUSE_OPENDIR => match fs.opendir(&req, header.nodeid, 0) {
            Ok(out) => state.reply_ok(ring, header.opcode, header.unique, &out),
            Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
        },
        FUSE_MKDIR => {
            let arg = unsafe { *(payload_ptr as *const FuseMkdirIn) };
            let name_ptr = unsafe { payload_ptr.add(mem::size_of::<FuseMkdirIn>()) };
            let name = unsafe { CStr::from_ptr(name_ptr as *const i8) };
            match fs.mkdir(&req, header.nodeid, name.to_bytes(), arg.mode) {
                Ok(entry) => state.reply_ok(ring, header.opcode, header.unique, &entry),
                Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
            }
        }
        FUSE_CREATE => {
            let arg = unsafe { *(payload_ptr as *const FuseCreateIn) };
            let name_ptr = unsafe { payload_ptr.add(mem::size_of::<FuseCreateIn>()) };
            let name = unsafe { CStr::from_ptr(name_ptr as *const i8) };
            match fs.create(&req, header.nodeid, name.to_bytes(), arg.mode) {
                Ok((entry, open)) => {
                    let out = FuseCreateOut { entry, open };
                    state.reply_ok(ring, header.opcode, header.unique, &out)
                }
                Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
            }
        }
        FUSE_WRITE => {
            let arg = unsafe { *(payload_ptr as *const FuseWriteIn) };
            let data_ptr = unsafe { payload_ptr.add(mem::size_of::<FuseWriteIn>()) };
            let data = unsafe { slice::from_raw_parts(data_ptr, arg.size as usize) };
            match fs.write(&req, header.nodeid, arg.offset, data) {
                Ok(written) => {
                    let out = FuseWriteOut {
                        size: written,
                        padding: 0,
                    };
                    state.reply_ok(ring, header.opcode, header.unique, &out)
                }
                Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
            }
        }
        FUSE_READ => {
            let arg = unsafe { *(payload_ptr as *const FuseReadIn) };
            match fs.read(&req, header.nodeid, arg.offset, arg.size) {
                Ok(data) => {
                    let capped = &data[..data.len().min(arg.size as usize)];
                    state.reply_data(ring, header.opcode, header.unique, capped)
                }
                Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
            }
        }
        FUSE_READDIR => {
            let arg = unsafe { *(payload_ptr as *const FuseReadIn) };
            match fs.readdir(&req, header.nodeid, arg.offset) {
                Ok(data) => {
                    let capped = &data[..data.len().min(arg.size as usize)];
                    state.reply_data(ring, header.opcode, header.unique, capped)
                }
                Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
            }
        }
        FUSE_READDIRPLUS => {
            let arg = unsafe { *(payload_ptr as *const FuseReadIn) };
            match fs.readdirplus(&req, header.nodeid, arg.offset) {
                Ok(data) => {
                    let capped = &data[..data.len().min(arg.size as usize)];
                    state.reply_data(ring, header.opcode, header.unique, capped)
                }
                Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
            }
        }
        FUSE_UNLINK => {
            let name = unsafe { CStr::from_ptr(payload_ptr as *const i8) };
            match fs.unlink(&req, header.nodeid, name.to_bytes()) {
                Ok(()) => state.reply_ok(ring, header.opcode, header.unique, &()),
                Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
            }
        }
        FUSE_RMDIR => {
            let name = unsafe { CStr::from_ptr(payload_ptr as *const i8) };
            match fs.rmdir(&req, header.nodeid, name.to_bytes()) {
                Ok(()) => state.reply_ok(ring, header.opcode, header.unique, &()),
                Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
            }
        }
        FUSE_RENAME => {
            let arg = unsafe { *(payload_ptr as *const FuseRenameIn) };
            let name_ptr = unsafe { payload_ptr.add(mem::size_of::<FuseRenameIn>()) };
            let oldname = unsafe { CStr::from_ptr(name_ptr as *const i8) };
            let newname_ptr = unsafe { name_ptr.add(oldname.to_bytes_with_nul().len()) };
            let newname = unsafe { CStr::from_ptr(newname_ptr as *const i8) };

            match fs.rename(
                &req,
                header.nodeid,
                oldname.to_bytes(),
                arg.newdir,
                newname.to_bytes(),
            ) {
                Ok(()) => state.reply_ok(ring, header.opcode, header.unique, &()),
                Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
            }
        }
        FUSE_SYMLINK => {
            let name = unsafe { CStr::from_ptr(payload_ptr as *const i8) };
            let target_ptr = unsafe { payload_ptr.add(name.to_bytes_with_nul().len()) };
            let target = unsafe { CStr::from_ptr(target_ptr as *const i8) };
            match fs.symlink(&req, header.nodeid, name.to_bytes(), target.to_bytes()) {
                Ok(entry) => state.reply_ok(ring, header.opcode, header.unique, &entry),
                Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
            }
        }
        FUSE_READLINK => match fs.readlink(&req, header.nodeid) {
            Ok(target) => state.reply_data(ring, header.opcode, header.unique, &target),
            Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
        },
        FUSE_LINK => {
            let arg = unsafe { *(payload_ptr as *const FuseLinkIn) };
            let name_ptr = unsafe { payload_ptr.add(mem::size_of::<FuseLinkIn>()) };
            let name = unsafe { CStr::from_ptr(name_ptr as *const i8) };
            match fs.link(&req, arg.oldnodeid, header.nodeid, name.to_bytes()) {
                Ok(entry) => state.reply_ok(ring, header.opcode, header.unique, &entry),
                Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
            }
        }
        FUSE_STATFS => match fs.statfs(&req, header.nodeid) {
            Ok(out) => state.reply_ok(ring, header.opcode, header.unique, &out),
            Err(e) => state.reply_error(ring, header.opcode, header.unique, e),
        },
        _ => state.reply_error(ring, header.opcode, header.unique, libc::ENOSYS),
    }
}