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
    let _runtime_guard = runtime.enter();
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
                            let arg = abi_arg::<FuseInitIn>(&request_bytes)?;
                            let unique = header.unique;
                            let req = req.clone();
                            let tx = tx.clone();
                            tokio::task::spawn_blocking(move || {
                                let result = fs.init(&req, &arg).map(|v| abi_bytes(&v));
                                if tx.blocking_send(FuseChannelReply { unique, result }).is_err() {
                                    error!("Reactor dropped the reply channel");
                                }
                            });
                            if let Some(reply) = runtime.block_on(rx.recv()) {
                                match reply.result {
                                    Ok(data) => reply_data(&mut ring, fuse_fd, reply.unique, &data, &mut next_write_id, &mut pending_writes)?,
                                    Err(errno) => reply_error(&mut ring, fuse_fd, reply.unique, errno, &mut next_error_id, &mut pending_error)?,
                                }
                            }
                            Ok(())
                        }
                        FUSE_LOOKUP => {
                            let name = abi_name(&request_bytes, 0)?.to_vec();
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req|{
                                fs.lookup(&req, header.nodeid, &name).map(|v| abi_bytes(&v))
                            });
                            Ok(())
                        }
                        FUSE_GETATTR => {
                            let fs = Arc::clone(&fs_arc);
                            let req = req.clone();
                            let nodeid = header.nodeid;
                            let unique = header.unique;
                            let tx = tx.clone();
                            let _handle = tokio::task::spawn_blocking(move || {
                                let result = fs.getattr(&req, nodeid).map(|v| abi_bytes(&v));
                                if tx.blocking_send(FuseChannelReply { unique, result }).is_err() { error!("Reactor dropped the reply channel"); }
                            });
                            Ok(())
                        }
                        FUSE_SETATTR => {
                            let arg = abi_arg::<FuseSetAttrIn>(&request_bytes)?;
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req| {
                                fs.setattr(&req, header.nodeid, &arg).map(|v| abi_bytes(&v))
                            });
                            Ok(())
                        }
                        FUSE_ACCESS => {
                            let arg = abi_arg::<FuseAccessIn>(&request_bytes)?;
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req|{
                                fs.access(&req, header.nodeid, arg.mask).map(|_| Vec::new())
                            });
                            Ok(())
                        }
                        FUSE_OPEN => {
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req|{
                                fs.open(&req, header.nodeid, 0).map(|v| abi_bytes(&v))
                            });
                            Ok(())
                        }
                        FUSE_OPENDIR => {
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req|{
                                fs.opendir(&req, header.nodeid, 0).map(|v| abi_bytes(&v))
                            });
                            Ok(())
                        }
                        FUSE_MKDIR => {
                            let arg = abi_arg::<FuseMkdirIn>(&request_bytes)?;
                            let name = abi_name(&request_bytes, mem::size_of::<FuseMkdirIn>())?.to_vec();
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req|{
                                fs.mkdir(&req, header.nodeid, &name, arg.mode).map(|v| abi_bytes(&v))
                            });
                            Ok(())
                        }
                        FUSE_CREATE => {
                            let arg = abi_arg::<FuseCreateIn>(&request_bytes)?;
                            let name = abi_name(&request_bytes, mem::size_of::<FuseCreateIn>())?.to_vec();
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req|{
                                fs.create(&req, header.nodeid, &name, arg.mode).map(|(entry, open)| abi_bytes(&FuseCreateOut { entry, open }))
                            });
                            Ok(())
                        }
                        FUSE_WRITE => {
                            let arg = abi_arg::<FuseWriteIn>(&request_bytes)?;
                            let start = mem::size_of::<FuseInHeader>()+mem::size_of::<FuseWriteIn>();
                            let data_ptr = unsafe { request_bytes.as_ptr().add(start) };
                            let data = unsafe { slice::from_raw_parts(data_ptr , arg.size as usize) };
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req|{
                                fs.write(&req, header.nodeid, arg.offset, &data).map(|size| abi_bytes(&FuseWriteOut { size, padding: 0 }))
                            });
                            Ok(())
                        }
                        FUSE_READ => {
                            let arg = abi_arg::<FuseReadIn>(&request_bytes)?;
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req|{
                                fs.read(&req, header.nodeid, arg.offset, arg.size)
                            });
                            Ok(())
                        }
                        FUSE_READDIR => {
                            let arg = abi_arg::<FuseReadIn>(&request_bytes)?;
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req| {
                                fs.readdir(&req, header.nodeid, arg.offset)
                            });
                            Ok(())
                        }
                        FUSE_READDIRPLUS => {
                            let arg = abi_arg::<FuseReadIn>(&request_bytes)?;
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req| {
                                fs.readdirplus(&req, header.nodeid, arg.offset)
                            });
                            Ok(())
                        }
                        FUSE_UNLINK => {
                            let name = abi_name(&request_bytes, 0)?.to_vec();
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req| {
                                fs.unlink(&req, header.nodeid, &name).map(|_| Vec::new())
                            });
                            Ok(())
                        }
                        FUSE_RMDIR => {
                            let name = abi_name(&request_bytes, 0)?.to_vec();
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req| {
                                fs.rmdir(&req, header.nodeid, &name).map(|_| Vec::new())
                            });
                            Ok(())
                        }
                        FUSE_RENAME => {
                            let arg = abi_arg::<FuseRenameIn>(&request_bytes)?;
                            let first = abi_name(&request_bytes, mem::size_of::<FuseRenameIn>())?;
                            let old_len = first.len() + 1;
                            let oldname = first.to_vec();
                            let newname = abi_name(&request_bytes, mem::size_of::<FuseRenameIn>() + old_len)?.to_vec();
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req|{
                                fs.rename(&req, header.nodeid, &oldname, arg.newdir, &newname).map(|_| Vec::new())
                            });
                            Ok(())
                        }
                        FUSE_SYMLINK => {
                            let first = abi_name(&request_bytes, 0)?;
                            let next = first.len() + 1;
                            let name = first.to_vec();
                            let target = abi_name(&request_bytes, next)?.to_vec();
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req|{
                                fs.symlink(&req, header.nodeid, &name, &target).map(|v| abi_bytes(&v))
                            });
                            Ok(())
                        }
                        FUSE_READLINK => {
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req|{
                                fs.readlink(&req, header.nodeid)
                            });
                            Ok(())
                        }
                        FUSE_LINK => {
                            let arg = abi_arg::<FuseLinkIn>(&request_bytes)?;
                            let name = abi_name(&request_bytes, mem::size_of::<FuseLinkIn>())?.to_vec();
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req|{
                                fs.link(&req, arg.oldnodeid, header.nodeid, &name).map(|v| abi_bytes(&v))
                            });
                            Ok(())
                        }
                        FUSE_STATFS => {
                            spawn_reply(&fs_arc, &tx, req.clone(), header.unique, 
                            move |fs, req|{
                                fs.statfs(&req, header.nodeid).map(|v| abi_bytes(&v))
                            });
                            Ok(())
                        }
                        _ => reply_error(&mut ring, fuse_fd, header.unique, libc::ENOSYS, &mut next_error_id, &mut pending_error),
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
                    Some(pending_buf) => {
                        if result < 0 {
                            error!("write {} failed: {}", write_id, result);
                        } else if result as usize != pending_buf.len() {
                            error!(
                                "write {} was short: wrote {} of {} bytes",
                                write_id, result, pending_buf.len()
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
                    Some(pending_buf) => {
                        if result < 0 {
                            error!("error reply write {} failed: {}", error_id, result);
                        } else if result as usize != pending_buf.len() {
                            error!(
                                "error reply write {} was short: wrote {} of {} bytes",
                                error_id, result, pending_buf.len()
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

fn abi_bytes<T>(value: &T) -> Vec<u8> {
    unsafe { slice::from_raw_parts(value as *const T as *const u8, mem::size_of::<T>()).to_vec() }
}

fn abi_arg<T: Copy>(request: &[u8]) -> io::Result<T> {
    let ptr = mem::size_of::<FuseInHeader>();
    Ok(unsafe { *(ptr as *const T) })
}

fn abi_name(request: &[u8], offset_after_header: usize) -> io::Result<&[u8]> {
    let start = mem::size_of::<FuseInHeader>() + offset_after_header;
    let head = unsafe { request.as_ptr().add(start) };
    let name = unsafe { CStr::from_ptr(head.cast()).to_bytes()};
    Ok(name)
}

fn spawn_reply<F, Op>(fs: &Arc<F>, tx: &tokio::sync::mpsc::Sender<FuseChannelReply>, req: Request, unique: u64, op: Op)
where F: FileSystem + Send + Sync + 'static, Op: FnOnce(Arc<F>, Request) -> Result<Vec<u8>, i32> + Send + 'static {
    let fs = Arc::clone(fs);
    let tx = tx.clone();
    tokio::task::spawn_blocking(move || {
        let result = op(fs, req);
        if tx.blocking_send(FuseChannelReply { unique, result }).is_err() {
            error!("Reactor dropped the reply channel");
        }
    });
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