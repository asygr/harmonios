use super::*;

#[derive(Clone, Copy, Default)]
pub(super) enum ReplySender {
    #[default]
    LocalProcess,
    // The compatibility kernel owns the guest's bootstrap namespace.
    Bootstrap,
    Kernel,
}

#[derive(Clone, Copy)]
pub(super) struct PendingReply {
    pub(super) bytes: [u8; MACH_SERVICE_REPLY_CAPACITY + MAX_TRAILER_SIZE],
    pub(super) length: usize,
    pub(super) port: u32,
    pub(super) sender: ReplySender,
    pub(super) out_of_line: Option<MachOutOfLine>,
}

impl Default for PendingReply {
    fn default() -> Self {
        Self {
            bytes: [0; MACH_SERVICE_REPLY_CAPACITY + MAX_TRAILER_SIZE],
            length: 0,
            port: 0,
            sender: ReplySender::LocalProcess,
            out_of_line: None,
        }
    }
}

// Ordinary local Mach messages (not XPC replies) have a separate FIFO. They
// share the bounded transport claim and notification epoch so a sender on one
// guest thread can wake a RunLoop receive on another without host allocation.
#[derive(Clone, Copy)]
pub(super) struct LocalMessage {
    pub(super) bytes: [u8; LOCAL_MESSAGE_BYTES],
    pub(super) length: usize,
    pub(super) port: u32,
    pub(super) auxiliary: [u8; 128],
    pub(super) auxiliary_length: usize,
    pub(super) sender: ReplySender,
}

impl Default for LocalMessage {
    fn default() -> Self {
        Self {
            bytes: [0; LOCAL_MESSAGE_BYTES],
            length: 0,
            port: 0,
            auxiliary: [0; 128],
            auxiliary_length: 0,
            sender: ReplySender::LocalProcess,
        }
    }
}

pub(super) struct Buffers {
    pub(super) request: [u8; 4096],
    pub(super) replies: [PendingReply; REPLY_CAPACITY],
    pub(super) reply_count: usize,
    pub(super) local_messages: [LocalMessage; LOCAL_MESSAGE_CAPACITY],
    pub(super) local_head: usize,
    pub(super) local_message_count: usize,
    pub(super) connections: [u32; 64],
    /// The launchd-pipe endpoint handed to the guest after the "w00t"
    /// registration. Modern (launchd-managed) bootstrap lookups arrive here.
    pub(super) pipe_port: u32,
}

pub(super) fn current_thread_token() -> u64 {
    // Use pthread_self() directly (signal-handler safe, zero TLS lock/alloc).
    // Bit 0 ensures the token is always non-zero.
    #[cfg(unix)]
    {
        extern "C" {
            fn pthread_self() -> usize;
        }
        (unsafe { pthread_self() } as u64) | 1
    }
    #[cfg(not(unix))]
    {
        static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
        thread_local! {
            static TOKEN: u64 = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        }
        TOKEN.with(|t| *t)
    }
}

pub(crate) struct State {
    pub(super) owner_tid: AtomicU64,
    pub(super) waiters: AtomicU32,
    pub(super) lock_mu: Mutex<()>,
    pub(super) lock_cv: Condvar,
    pub(super) scene_port: AtomicU32,
    pub(super) scene_sent: AtomicU64,
    pub(super) scene_received: AtomicU64,
    pub(super) buffers: UnsafeCell<Box<Buffers>>,
    pub(crate) ready: Condvar,
    pub(crate) epoch: Mutex<u64>,
}

impl Default for State {
    fn default() -> Self {
        // Heap-allocate Buffers directly via alloc_zeroed so Process::new never
        // places ~180 KB on a thread's stack (critical on 128 KB musl stacks).
        let layout = std::alloc::Layout::new::<Buffers>();
        let boxed = unsafe {
            let ptr = std::alloc::alloc_zeroed(layout) as *mut Buffers;
            if ptr.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            // Write valid default values for any non-all-zero fields (Option::None
            // with niche or enums) via raw pointers without materializing `&mut`
            // references over zeroed memory.
            let replies_ptr = std::ptr::addr_of_mut!((*ptr).replies).cast::<PendingReply>();
            for i in 0..REPLY_CAPACITY {
                std::ptr::write(replies_ptr.add(i), PendingReply::default());
            }
            let local_ptr = std::ptr::addr_of_mut!((*ptr).local_messages).cast::<LocalMessage>();
            for i in 0..LOCAL_MESSAGE_CAPACITY {
                std::ptr::write(local_ptr.add(i), LocalMessage::default());
            }
            Box::from_raw(ptr)
        };
        Self {
            owner_tid: AtomicU64::new(0),
            waiters: AtomicU32::new(0),
            lock_mu: Mutex::new(()),
            lock_cv: Condvar::new(),
            scene_port: AtomicU32::new(0),
            scene_sent: AtomicU64::new(0),
            scene_received: AtomicU64::new(0),
            ready: Condvar::new(),
            epoch: Mutex::new(0),
            buffers: UnsafeCell::new(boxed),
        }
    }
}

// Same-thread re-entrant access returns None (no deadlock), while concurrent
// sibling threads wait briefly instead of dropping XPC messages.
unsafe impl Sync for State {}
struct Claim<'a>(&'a State);
impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.0.owner_tid.store(0, Ordering::SeqCst);
        if self.0.waiters.load(Ordering::SeqCst) > 0 {
            let _guard = self.0.lock_mu.lock().unwrap_or_else(|e| e.into_inner());
            self.0.lock_cv.notify_all();
        }
    }
}

impl State {
    pub(crate) fn notify(&self) {
        let mut epoch = self.epoch.lock().unwrap_or_else(|e| e.into_inner());
        *epoch = epoch.wrapping_add(1);
        self.ready.notify_all();
    }

    pub(in crate::darwin) fn notification_epoch(&self) -> u64 {
        *self.epoch.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(in crate::darwin) fn wait_for_notification(&self, observed: u64, timeout: Option<Duration>) -> u64 {
        let epoch = self.epoch.lock().unwrap_or_else(|e| e.into_inner());
        if *epoch != observed {
            return *epoch;
        }
        let epoch = match timeout {
            Some(duration) => {
                self.ready
                    .wait_timeout(epoch, duration)
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            }
            None => self.ready.wait(epoch).unwrap_or_else(|e| e.into_inner()),
        };
        *epoch
    }

    pub(super) fn with<T>(&self, operation: impl FnOnce(&mut Buffers) -> T) -> Option<T> {
        let me = current_thread_token();
        match self
            .owner_tid
            .compare_exchange(0, me, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => {}
            Err(cur) if cur == me => return None,
            Err(_) => {
                self.waiters.fetch_add(1, Ordering::SeqCst);
                let mut guard = self.lock_mu.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    match self
                        .owner_tid
                        .compare_exchange(0, me, Ordering::SeqCst, Ordering::SeqCst)
                    {
                        Ok(_) => break,
                        Err(cur) if cur == me => {
                            self.waiters.fetch_sub(1, Ordering::Release);
                            return None;
                        }
                        Err(_) => {
                            guard = self
                                .lock_cv
                                .wait_timeout(guard, Duration::from_millis(2))
                                .unwrap_or_else(|e| e.into_inner())
                                .0;
                        }
                    }
                }
                drop(guard);
                self.waiters.fetch_sub(1, Ordering::Release);
            }
        }
        let _claim = Claim(self);
        Some(operation(unsafe { &mut *self.buffers.get() }))
    }
}

impl Buffers {
    pub(super) fn push_reply(
        &mut self,
        port: u32,
        sender: ReplySender,
        build: impl FnOnce(&mut [u8; 512]) -> usize,
    ) -> bool {
        self.push_mach_reply(port, sender, None, |bytes| {
            build(bytes.first_chunk_mut().unwrap())
        })
    }

    pub(super) fn push_mach_reply(
        &mut self,
        port: u32,
        sender: ReplySender,
        out_of_line: Option<MachOutOfLine>,
        build: impl FnOnce(&mut [u8]) -> usize,
    ) -> bool {
        if self.reply_count == self.replies.len() {
            return false;
        }
        let reply = &mut self.replies[self.reply_count];
        reply.bytes.fill(0);
        reply.port = port;
        reply.sender = sender;
        reply.out_of_line = out_of_line;
        reply.length = build(&mut reply.bytes[..MACH_SERVICE_REPLY_CAPACITY]);
        self.reply_count += 1;
        true
    }

    pub(super) fn remove_reply(&mut self, index: usize) {
        for position in index..self.reply_count - 1 {
            self.replies[position] = self.replies[position + 1];
        }
        self.reply_count -= 1;
        self.replies[self.reply_count] = PendingReply::default();
    }

    #[inline]
    pub(super) fn local_slot_index(&self, logical_index: usize) -> usize {
        (self.local_head + logical_index) % LOCAL_MESSAGE_CAPACITY
    }

    #[inline]
    pub(super) fn local_message_at(&self, logical_index: usize) -> &LocalMessage {
        &self.local_messages[self.local_slot_index(logical_index)]
    }

    #[inline]
    pub(super) fn local_message_at_mut(&mut self, logical_index: usize) -> &mut LocalMessage {
        let phys = self.local_slot_index(logical_index);
        &mut self.local_messages[phys]
    }

    #[inline]
    pub(super) fn local_push_slot(&mut self) -> Option<&mut LocalMessage> {
        if self.local_message_count == LOCAL_MESSAGE_CAPACITY {
            None
        } else {
            let phys = (self.local_head + self.local_message_count) % LOCAL_MESSAGE_CAPACITY;
            Some(&mut self.local_messages[phys])
        }
    }

    pub(super) fn remove_local_message(&mut self, index: usize) {
        if index == 0 {
            self.local_messages[self.local_head] = LocalMessage::default();
            self.local_head = (self.local_head + 1) % LOCAL_MESSAGE_CAPACITY;
            self.local_message_count -= 1;
            return;
        }
        for position in index..self.local_message_count - 1 {
            let dst = self.local_slot_index(position);
            let src = self.local_slot_index(position + 1);
            self.local_messages[dst] = self.local_messages[src];
        }
        self.local_message_count -= 1;
        let last = self.local_slot_index(self.local_message_count);
        self.local_messages[last] = LocalMessage::default();
    }
}

