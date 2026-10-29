use crate::ll::fuse_abi::*;
use io_uring::{IoUring, opcode, types};
use libc::recv;
use tokio::sync::broadcast::error;
use std::io;
use std::mem;
use std::os::unix::io::RawFd;
use std::slice;
use std::collections::HashMap;
use std::ffi::CStr;
use std::sync::Arc;
use crate::{FileSystem, Request};
use tracing::{info, debug, error, warn};

const MAX_WRITE_SIZE: u32 = 1024 * 1024;
const FUSE_BUFFER_SIZE: usize = (MAX_WRITE_SIZE as usize) + 4096;
const READ_TAG: u64 = 0x01;
const WRITE_TAG: u64 = 0x02;
const ERROR_TAG: u64 = 0x03;

pub fn run_uring_loop<F>(fuse_fd: RawFd , fs: F) -> io::Result<()> 
where F: FileSystem + Send + Sync + 'static {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(io::Error::other)?;

    let mut ring = IoUring::new(8)?;
    let mut buf = vec![0u8; FUSE_BUFFER_SIZE];
    let fs_arc = Arc::new(fs);
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let mut next_write_id: u64 = 0x0002;
    let mut next_error_id: u64 = 0x0003;
    let mut pending_writes: HashMap<u64, Vec<u8>> = HashMap::new();
    let mut pending_error: HashMap<u64, Vec<u8>> = HashMap::new();

    let read_op = opcode::Read::new(types::Fd(fuse_fd), buf.as_mut_ptr(), buf.len() as _)
        .offset(-1i64 as u64)
        .build()
        .user_data(READ_TAG);

    unsafe { ring.submission().push(&read_op).expect("submission queue full"); }
    ring.submit()?;
    // println!("Entered io_uring event loop...");

    info!("Entered io_uring event loop...");

    loop {
        ring.submit_and_wait(1)?;
        let cqe = ring.completion().next().expect("completion queue empty");

        // read completion = 0x01, write completion = 0x(PQR2) ie ends with a 2 hexdec
        match cqe.user_data()&0x0F {
            READ_TAG => {
                if cqe.result() <= 0 {
                    let res = cqe.result();
                    // -19 (-ENODEV) or 0 means the FUSE connection was unmounted gracefully
                    if res == -libc::ENODEV || res == 0 {
                        // println!("FUSE session terminated (unmounted gracefully).");
                        info!("FUSE session terminated (unmounted gracefully).");
                    } else {
                        // eprintln!("Read error from FUSE device: {}", res);
                        error!("Read error from FUSE device: {}", res);
                    }
                    break;
                }

                let bytes_read = cqe.result() as usize;
                if bytes_read >= mem::size_of::<FuseInHeader>() {
                    let request_bytes = buf[..bytes_read].to_vec();
                    let header = unsafe { 
                        request_bytes
                        .as_ptr()
                        .cast::<FuseInHeader>()
                        .read_unaligned()
                    };
                    
                    // CREATE THE REQUEST CONTEXT
                    let req = Request {
                        unique: header.unique,
                        uid: header.uid,
                        gid: header.gid,
                        pid: header.pid,
                    };

                    let res = match header.opcode {
                        FUSE_INIT => {
                            let fs = Arc::clone(&fs_arc);
                            let ptr = unsafe { request_bytes.as_ptr().add(mem::size_of::<FuseInHeader>()) };
                            let arg = unsafe { *(ptr as *const FuseInitIn) };
                            let req = req.clone();

                            let unique = header.unique;
                            let tx = tx.clone();
                            let _handle = tokio::task::spawn_blocking(move || {
                                let result = fs.init(&req, &arg);
                                let reply_result : Result<Vec<u8>, i32> = result.map(|val| {
                                    unsafe {
                                        slice::from_raw_parts(
                                            &val as *const FuseInitOut as *const u8,
                                            mem::size_of::<FuseInitOut>(),
                                        ).to_vec()
                                    }
                                });

                                let reply = FuseChannelReply {
                                    unique : unique,
                                    result : reply_result,
                                };

                                if tx.blocking_send(reply).is_err() {
                                    error!("Reactor dropped the reply channel");
                                }
                            });

                            let received = runtime.block_on(rx.recv());

                            match received {
                                Some(reply) => {
                                    info!("Received reply for unique={}", reply.unique);

                                    match reply.result {
                                        Ok(data) => {
                                            info!("FUSE_INIT succeeded; payload size={} bytes", data.len());

                                            if let Err(e) = reply_data(&mut ring, fuse_fd, reply.unique, &data, &mut next_write_id, &mut pending_writes) {
                                                error!("Failed to send FUSE_INIT reply: {}", e);
                                            }
                                        }
                                        Err(errno) => {
                                            error!("FUSE_INIT failed with errno={}", errno);

                                            if let Err(e) = reply_error( &mut ring, fuse_fd, reply.unique, errno,  &mut next_error_id, &mut pending_error) {
                                                error!("Failed to send FUSE_INIT error reply: {}", e);
                                            }
                                        }
                                    }
                                }
                                None => {
                                    error!("Reply channel closed before a result was received");
                                }
                            }


                            // match task_result {
                            //     Ok(Ok(entry)) => reply_ok(&mut ring, fuse_fd, header.unique, &entry),
                            //     Ok(Err(e)) => reply_error(&mut ring, fuse_fd, header.unique, e),
                            //     Err(e) => {
                            //         error!("Tokio blocking task failed: {}", e);
                            //         reply_error(&mut ring, fuse_fd, header.unique, libc::EIO)
                            //     }
                            // }
                            Ok(())
                        },
                        FUSE_LOOKUP => {
                            let fs = Arc::clone(&fs_arc);
                            let ptr = unsafe { request_bytes.as_ptr().add(mem::size_of::<FuseInHeader>()) };
                            let name = unsafe { CStr::from_ptr(ptr as *const i8) };
                            match fs.lookup(&req, header.nodeid, name.to_bytes()) {
                                Ok(entry) => reply_ok(&mut ring, fuse_fd, header.unique, &entry, &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_GETATTR => {
                            let fs = Arc::clone(&fs_arc);
                            match fs.getattr(&req, header.nodeid) {
                                Ok(out) => reply_ok(&mut ring, fuse_fd, header.unique, &out, &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_SETATTR => {
                            let fs = Arc::clone(&fs_arc);
                            let ptr = unsafe { request_bytes.as_ptr().add(mem::size_of::<FuseInHeader>()) };
                            let arg = unsafe { *(ptr as *const FuseSetAttrIn) };
                            match fs.setattr(&req, header.nodeid, &arg) {
                                Ok(out) => reply_ok(&mut ring, fuse_fd, header.unique, &out, &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_ACCESS => {
                            let fs = Arc::clone(&fs_arc);
                            let ptr = unsafe { request_bytes.as_ptr().add(mem::size_of::<FuseInHeader>()) };
                            let arg = unsafe { *(ptr as *const FuseAccessIn) };
                            match fs.access(&req, header.nodeid, arg.mask) {
                                Ok(_) => reply_ok(&mut ring, fuse_fd, header.unique, &(), &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_OPEN => {
                            let fs = Arc::clone(&fs_arc);
                            match fs.open(&req, header.nodeid, 0) {
                                Ok(out) => reply_ok(&mut ring, fuse_fd, header.unique, &out, &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_OPENDIR => {
                            let fs = Arc::clone(&fs_arc);
                            match fs.opendir(&req, header.nodeid, 0) {
                                Ok(out) => reply_ok(&mut ring, fuse_fd, header.unique, &out, &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_MKDIR => {
                            let fs = Arc::clone(&fs_arc);
                            let ptr = unsafe { request_bytes.as_ptr().add(mem::size_of::<FuseInHeader>()) };
                            let arg = unsafe { *(ptr as *const FuseMkdirIn) };
                            let name_ptr = unsafe { ptr.add(mem::size_of::<FuseMkdirIn>()) };
                            let name = unsafe { CStr::from_ptr(name_ptr as *const i8) };
                            match fs.mkdir(&req, header.nodeid, name.to_bytes(), arg.mode) {
                                Ok(entry) => reply_ok(&mut ring, fuse_fd, header.unique, &entry, &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_CREATE => {
                            let fs = Arc::clone(&fs_arc);
                            let ptr = unsafe { request_bytes.as_ptr().add(mem::size_of::<FuseInHeader>()) };
                            let arg = unsafe { *(ptr as *const FuseCreateIn) };
                            let name_ptr = unsafe { ptr.add(mem::size_of::<FuseCreateIn>()) };
                            let name = unsafe { CStr::from_ptr(name_ptr as *const i8) };
                            match fs.create(&req, header.nodeid, name.to_bytes(), arg.mode) {
                                Ok((entry , open)) => {
                                    let out = FuseCreateOut {entry , open};
                                    reply_ok(&mut ring, fuse_fd, header.unique, &out, &mut next_write_id, &mut pending_writes)
                                },
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_WRITE => {
                            let fs = Arc::clone(&fs_arc);
                            let ptr = unsafe { request_bytes.as_ptr().add(mem::size_of::<FuseInHeader>()) };
                            let arg = unsafe { *(ptr as *const FuseWriteIn) };
                            let data_ptr = unsafe { ptr.add(mem::size_of::<FuseWriteIn>()) };
                            let data = unsafe { slice::from_raw_parts(data_ptr , arg.size as usize) };
                            match fs.write(&req, header.nodeid, arg.offset, data) {
                                Ok(written) => {
                                    let out = FuseWriteOut { size: written, padding: 0 };
                                    reply_ok(&mut ring, fuse_fd, header.unique, &out, &mut next_write_id, &mut pending_writes)
                                }
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_READ => {
                            let fs = Arc::clone(&fs_arc);
                            let ptr = unsafe { request_bytes.as_ptr().add(mem::size_of::<FuseInHeader>()) };
                            let arg = unsafe { *(ptr as *const FuseReadIn) };
                            match fs.read(&req, header.nodeid, arg.offset, arg.size) {
                                Ok(data) => reply_data(&mut ring, fuse_fd, header.unique, &data, &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_READDIR => {
                            let fs = Arc::clone(&fs_arc);
                            let ptr = unsafe { request_bytes.as_ptr().add(mem::size_of::<FuseInHeader>()) };
                            let arg = unsafe { *(ptr as *const FuseReadIn) };
                            match fs.readdir(&req, header.nodeid, arg.offset) {
                                Ok(data) => reply_data(&mut ring, fuse_fd, header.unique, &data, &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_READDIRPLUS => {
                            let fs = Arc::clone(&fs_arc);
                            reply_error(&mut ring , fuse_fd , header.unique, libc::ENOSYS,  &mut next_error_id, &mut pending_error)
                        },
                        FUSE_UNLINK => {
                            let fs = Arc::clone(&fs_arc);
                            let ptr = unsafe{ request_bytes.as_ptr().add(mem::size_of::<FuseInHeader>()) };
                            let name = unsafe{ CStr::from_ptr(ptr as *const i8) };
                            match fs.unlink(&req, header.nodeid, name.to_bytes()) {
                                Ok(()) => reply_ok(&mut ring, fuse_fd, header.unique, &(), &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_RMDIR => {
                            let fs = Arc::clone(&fs_arc);
                            let ptr = unsafe{ request_bytes.as_ptr().add(mem::size_of::<FuseInHeader>()) };
                            let name = unsafe{ CStr::from_ptr(ptr as *const i8) };
                            match fs.rmdir(&req, header.nodeid, name.to_bytes()) {
                                Ok(()) => reply_ok(&mut ring, fuse_fd, header.unique, &(), &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_RENAME => {
                            let fs = Arc::clone(&fs_arc);
                            let ptr = unsafe { request_bytes.as_ptr().add(mem::size_of::<FuseInHeader>()) };
                            let arg = unsafe { *(ptr as *const FuseRenameIn) };
                            let name_ptr = unsafe { ptr.add(mem::size_of::<FuseRenameIn>()) };
                            let oldname = unsafe { CStr::from_ptr(name_ptr as *const i8) };
                            // The new name starts right after the null terminator of the old name
                            let newname_ptr = unsafe { name_ptr.add(oldname.to_bytes_with_nul().len()) };
                            let newname = unsafe { CStr::from_ptr(newname_ptr as *const i8) };

                            match fs.rename(&req, header.nodeid, oldname.to_bytes(), arg.newdir, newname.to_bytes()) {
                                Ok(()) => reply_ok(&mut ring, fuse_fd, header.unique, &(), &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_SYMLINK => {
                            let fs = Arc::clone(&fs_arc);
                            let ptr = unsafe { request_bytes.as_ptr().add(mem::size_of::<FuseInHeader>())};
                            let name = unsafe { CStr::from_ptr(ptr as *const i8) };
                            let target_ptr = unsafe { ptr.add(name.to_bytes_with_nul().len())};
                            let target = unsafe { CStr::from_ptr(target_ptr as *const i8) };
                            match fs.symlink(&req, header.nodeid, name.to_bytes(), target.to_bytes()) {
                                Ok(entry) => reply_ok(&mut ring, fuse_fd, header.unique, &entry, &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_READLINK => {
                            let fs = Arc::clone(&fs_arc);
                            match fs.readlink(&req, header.nodeid) {
                                Ok(target) => reply_data(&mut ring, fuse_fd, header.unique, &target, &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_LINK => {
                            let fs = Arc::clone(&fs_arc);
                            let ptr = unsafe { request_bytes.as_ptr().add(mem::size_of::<FuseInHeader>()) };
                            let arg = unsafe { *(ptr as *const FuseLinkIn) };
                            let name_ptr = unsafe { ptr.add(mem::size_of::<FuseLinkIn>()) };
                            let name = unsafe { CStr::from_ptr(name_ptr as *const i8) };
                            match fs.link(&req, arg.oldnodeid, header.nodeid, name.to_bytes()) {
                                Ok(entry) => reply_ok(&mut ring, fuse_fd, header.unique, &entry, &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        FUSE_STATFS => {
                            let fs = Arc::clone(&fs_arc);
                            match fs.statfs(&req, header.nodeid) {
                                Ok(out) => reply_ok(&mut ring, fuse_fd, header.unique, &out, &mut next_write_id, &mut pending_writes),
                                Err(e) => reply_error(&mut ring, fuse_fd, header.unique, e,  &mut next_error_id, &mut pending_error),
                            }
                        },
                        _ => reply_error(&mut ring, fuse_fd, header.unique, libc::ENOSYS,  &mut next_error_id, &mut pending_error),
                    };
                    if let Err(e) = res { eprintln!("IO error: {}", e); }
                }

                unsafe { ring.submission().push(&read_op).expect("submission queue full"); }
                ring.submit()?;
            }
            WRITE_TAG => {
                let write_id = &cqe.user_data();
                let result  = cqe.result();
                match pending_writes.get(&cqe.user_data()){
                    Some(a) => {
                        if result < 0 {
                            error!("write {} failed: {}", write_id, result);
                        } else if result as usize != buf.len() {
                            error!(
                                "write {} was short: wrote {} of {} bytes",
                                write_id, result, buf.len()
                            );
                        }
                    } 
                    None => {error!("unrecognized completion request");}
                }
                pending_writes.remove(&write_id);
            }
            ERROR_TAG => {
                let result = cqe.result();
                let error_id = &cqe.user_data();
                match pending_error.get(error_id){
                    Some(a) => {
                        if result < 0 {
                            error!("error reply write {} failed: {}", error_id, result);
                        } else if result as usize != buf.len() {
                            error!(
                                "error reply write {} was short: wrote {} of {} bytes",
                                error_id, result, buf.len()
                            );
                        }
                    } 
                    None => {error!("unrecognized completion request");}
                }
                pending_error.remove(&cqe.user_data());
            }
            _ => {
                error!(
                    "Unknown io_uring completion ID: {:#x}",
                    cqe.user_data()
                );
            }   
        }

        
    }
    Ok(())
}

fn reply_ok<T: Sized>(ring: &mut IoUring, fd: RawFd, unique: u64, val:&T, next_write_id: &mut u64, pending_writes: &mut HashMap<u64, Vec<u8>>) -> io::Result<()> {
    if mem::size_of::<T>() == 0 {
        return reply_data(ring, fd, unique, &[], next_write_id, pending_writes);
    }
    let slice = unsafe { slice::from_raw_parts(val as *const T as *const u8, mem::size_of::<T>())};
    reply_data(ring , fd , unique, slice, next_write_id, pending_writes)
}

fn reply_data(ring: &mut IoUring, fd: RawFd, unique: u64, data: &[u8], next_write_id: &mut u64, pending_writes: &mut HashMap<u64, Vec<u8>>) -> io::Result<()> {
    let out = FuseOutHeader {len : (mem::size_of::<FuseOutHeader>() + data.len()) as u32 , error: 0 ,unique};
    let hdr_slice = unsafe { slice::from_raw_parts(&out as *const _ as *const u8, mem::size_of::<FuseOutHeader>())};
    let mut vec = Vec::with_capacity(hdr_slice.len() + data.len());
    vec.extend_from_slice(hdr_slice);
    vec.extend_from_slice(data);

    let write_id = *next_write_id;
    *next_write_id = (*next_write_id)
        .checked_add(0x10)
        .ok_or_else(|| io::Error::other("write ID counter overflow"))?;

    pending_writes.insert(write_id, vec);
    let buf = pending_writes
        .get(&write_id)
        .expect("pending write was just inserted");
    
    let op = opcode::Write::new(types::Fd(fd), buf.as_ptr(), buf.len() as _)
        .offset(-1i64 as u64)
        .build().user_data(write_id);
    unsafe{ 
        if ring.submission().push(&op).is_err(){
            pending_writes.remove(&write_id);
            return Err(io::Error::other("submission queue full"))
        }
    }
    // loop {
    //     ring.submit_and_wait(1)?;
    //     if let Some(cqe) = ring.completion().next() {
    //         if cqe.user_data() == 0x02 { break; }
    //     }
    // }
    Ok(())
}

fn reply_error(ring: &mut IoUring, fd: RawFd, unique: u64, err: i32, next_error_id: &mut u64, pending_error: &mut HashMap<u64, Vec<u8>>) -> io::Result<()> {
    let out = FuseOutHeader { len: mem::size_of::<FuseOutHeader>() as u32, error: -err, unique };
    let slice = unsafe { slice::from_raw_parts(&out as *const _ as *const u8, mem::size_of::<FuseOutHeader>()) };
    let vec = slice.to_vec();

    let error_id = *next_error_id;
    *next_error_id = (*next_error_id)
        .checked_add(0x10)
        .ok_or_else(|| io::Error::other("error ID counter overflow"))?;

    pending_error.insert(error_id, vec);
    let buf = pending_error
        .get(&error_id)
        .expect("pending error was just inserted");

    let op = opcode::Write::new(types::Fd(fd), buf.as_ptr(), buf.len() as _)
        .offset(-1i64 as u64)
        .build().user_data(error_id);
    unsafe { 
        if ring.submission().push(&op).is_err(){
            pending_error.remove(&error_id);
            return Err(io::Error::other("submission queue full"))
        } 
    }
    // loop {
    //     ring.submit_and_wait(1)?;
    //     if let Some(cqe) = ring.completion().next() {
    //         if cqe.user_data() == 0x03 { break; }
    //     }
    // }
    Ok(())
}