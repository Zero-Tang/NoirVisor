/*
 * NoirVisor Core in Rust
 *
 * Copyright (c) Zero Tang, 2018-2026. All rights reserved.
 *
 * This file is the reentrancy-aware lock of the debugger.
 *
 * This program is distributed in the hope that it will be useful, but
 * without any warranty (no matter implied warranty or merchantability
 * or fitness for a particular purpose, etc.).
 */

//! # Debugger Lock
//! The code that is printing can be interrupted by another code that prints on the same processor:
//! - The subverted host prints right after subversion, and a VM-Exit occurs meanwhile. Clearing `rflags.if` can't prevent
//!   this: Intel VT-x intercepts external interrupts regardless of `rflags.if` of the guest.
//! - An NMI or an exception arrives.
//!
//! The interrupted code can't release the lock until the interrupting code completes, so the interrupting code must not
//! wait for the lock. The lock records its owner in order to detect such circumstance. The output of the interrupting code
//! is deferred, and the interrupted code prints it on releasing the lock. In this way, no lines are torn apart.

use core::{
	arch::asm,
	cell::UnsafeCell,
	fmt,
	hint::spin_loop,
	sync::atomic::{AtomicU32, AtomicUsize, Ordering},
};

use super::DebuggerBackend;
use crate::xpf_core::asm::cpuid::cpuid2;

/// This value is the broadcast ID of x2APIC, so no processors have this ID.
const NO_PROCESSOR: u32 = u32::MAX;
/// The capacity of the deferred output in bytes.
const DEFERRED_CAPACITY: usize = 4096;

/// ## `current_processor` function
/// Get the APIC ID of the current processor. It is the same in both the host context and the subverted host.
fn current_processor() -> u32
{
	let (max_leaf, ..) = cpuid2(0, 0);
	let x2apic_id = if max_leaf >= 0xB { cpuid2(0xB, 0).3 } else { 0 };
	// The x2APIC ID is reported as zero if the extended topology is not supported.
	if x2apic_id == 0 { cpuid2(1, 0).1 >> 24 } else { x2apic_id }
}

/// Disables interrupts on the current processor. The `rflags` register is restored on drop.
struct InterruptBlocker
{
	old_rflags: usize,
}

impl InterruptBlocker
{
	fn new() -> Self
	{
		let old_rflags: usize;
		unsafe {
			asm!
			(
				"pushfq",
				"pop {flags}",
				"cli",
				flags=out(reg) old_rflags
			);
		}
		Self { old_rflags }
	}
}

impl Drop for InterruptBlocker
{
	fn drop(&mut self)
	{
		unsafe {
			asm!
			(
				"push {flags}",
				"popfq",
				flags=in(reg) self.old_rflags
			);
		}
	}
}

/// The output of the interrupting code. Only the owner of the lock may access it. \
/// The interrupting code always completes before the interrupted code resumes, so accesses are nested but never parallel.
struct DeferredOutput
{
	buffer: UnsafeCell<[u8; DEFERRED_CAPACITY]>,
	length: AtomicUsize,
}

unsafe impl Sync for DeferredOutput {}

impl DeferredOutput
{
	const fn new() -> Self
	{
		Self { buffer: UnsafeCell::new([0; DEFERRED_CAPACITY]), length: AtomicUsize::new(0) }
	}

	fn is_empty(&self) -> bool
	{
		self.length.load(Ordering::SeqCst) == 0
	}

	/// Appends the output. Returns `false` if there is not enough space.
	fn push(&self, data: *const u8, length: usize) -> bool
	{
		// Reserve the space before copying, so that the code interrupting this method won't overwrite it.
		let reserved = self.length.try_update(Ordering::SeqCst, Ordering::SeqCst, |used| {
			let end = used.checked_add(length)?;
			if end <= DEFERRED_CAPACITY { Some(end) } else { None }
		});
		match reserved
		{
			Ok(offset) =>
			{
				unsafe {
					data.copy_to_nonoverlapping(self.buffer.get().cast::<u8>().add(offset), length);
				}
				true
			}
			Err(_) => false,
		}
	}

	fn write_range(&self, backend: &dyn DebuggerBackend, start: usize, end: usize)
	{
		unsafe {
			backend.write(self.buffer.get().cast::<u8>().add(start).cast_const(), end - start);
		}
	}

	/// Prints everything, including the output appended while this method is running.
	fn drain(&self, backend: &dyn DebuggerBackend)
	{
		let mut printed = 0;
		loop
		{
			let end = self.length.load(Ordering::SeqCst);
			self.write_range(backend, printed, end);
			printed = end;
			if self.length.compare_exchange(end, 0, Ordering::SeqCst, Ordering::SeqCst).is_ok()
			{
				break;
			}
		}
	}
}

pub(super) struct DebuggerLock
{
	/// The APIC ID of the processor that holds the lock.
	owner: AtomicU32,
	/// The APIC ID of the processor that is panicking.
	panicking: AtomicU32,
	deferred: DeferredOutput,
}

impl DebuggerLock
{
	pub(super) const fn new() -> Self
	{
		Self { owner: AtomicU32::new(NO_PROCESSOR), panicking: AtomicU32::new(NO_PROCESSOR), deferred: DeferredOutput::new() }
	}

	fn try_acquire(&self, processor: u32) -> Result<u32, u32>
	{
		self.owner.compare_exchange(NO_PROCESSOR, processor, Ordering::SeqCst, Ordering::SeqCst)
	}

	/// ## `lock` method
	/// Acquire the exclusive access to the `backend`. Interrupts are disabled until the guard is dropped. \
	/// If the current processor already holds the lock, this method returns immediately and the output will be deferred.
	pub(super) fn lock<'a>(&'a self, backend: &'a dyn DebuggerBackend) -> DebuggerGuard<'a>
	{
		// Disable interrupts at first. Otherwise, the operating system may switch the processor.
		let blocker = InterruptBlocker::new();
		let processor = current_processor();
		let nested = loop
		{
			match self.try_acquire(processor)
			{
				Ok(_) => break false,
				Err(owner) if owner == processor => break true,
				Err(_) => spin_loop(),
			}
		};
		DebuggerGuard { lock: self, backend, processor, nested, _blocker: blocker }
	}

	/// ## `enter_panic` method
	/// Stop deferring the output of the current processor. The interrupted code will never resume to print it.
	pub(super) fn enter_panic(&self, backend: &dyn DebuggerBackend)
	{
		let _blocker = InterruptBlocker::new();
		let processor = current_processor();
		self.panicking.store(processor, Ordering::SeqCst);
		if self.owner.load(Ordering::SeqCst) == processor
		{
			self.deferred.write_range(backend, 0, self.deferred.length.load(Ordering::SeqCst));
		}
	}
}

/// The exclusive access to the debugger.
pub(super) struct DebuggerGuard<'a>
{
	lock: &'a DebuggerLock,
	backend: &'a dyn DebuggerBackend,
	processor: u32,
	/// The current processor has already held the lock before this guard is created.
	nested: bool,
	/// Fields are dropped after the guard itself, so interrupts are restored after the lock is released.
	_blocker: InterruptBlocker,
}

impl DebuggerGuard<'_>
{
	/// ## Safety
	/// Make sure `buffer` has the size of `length`.
	pub(super) unsafe fn write(&mut self, buffer: *const u8, length: usize) -> bool
	{
		let defer = self.nested && self.lock.panicking.load(Ordering::SeqCst) != self.processor;
		// If there is no space to defer the output, tearing a line apart is better than losing the output.
		if defer && self.lock.deferred.push(buffer, length) { true } else { unsafe { self.backend.write(buffer, length) } }
	}

	/// ## Safety
	/// Make sure `buffer` has the size of `length` and is mutable.
	pub(super) unsafe fn read(&mut self, buffer: *mut u8, length: usize) -> bool
	{
		unsafe { self.backend.read(buffer, length) }
	}
}

impl fmt::Write for DebuggerGuard<'_>
{
	fn write_str(&mut self, s: &str) -> fmt::Result
	{
		// Avoid copying the formatted string. Directly pass-thru to the debugger output.
		let r = unsafe { self.write(s.as_ptr(), s.len()) };
		if r { Ok(()) } else { Err(fmt::Error) }
	}
}

impl Drop for DebuggerGuard<'_>
{
	fn drop(&mut self)
	{
		if self.nested
		{
			// The interrupted code is responsible for releasing the lock.
			return;
		}
		loop
		{
			self.lock.deferred.drain(self.backend);
			self.lock.owner.store(NO_PROCESSOR, Ordering::SeqCst);
			// More output might be deferred right before the lock is released.
			// If another processor has acquired the lock in the meantime, it will print the deferred output.
			if self.lock.deferred.is_empty() || self.lock.try_acquire(self.processor).is_err()
			{
				break;
			}
		}
	}
}
