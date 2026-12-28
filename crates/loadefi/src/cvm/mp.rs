/*
 * NoirVisor Core in Rust
 *
 * Copyright (c) Zero Tang, 2018-2026. All rights reserved.
 *
 * This file contains multi-processor CVM tests for the NoirVisor UEFI loader.
 * These tests look for cache-consistency bugs across physical processors:
 * stale NPT translations, stale VMCB caches upon vCPU migration,
 * stale instruction caches, and memory coherence among the host and vCPUs.
 *
 * This program is distributed in the hope that it will be useful, but
 * without any warranty (no matter implied warranty or merchantability
 * or fitness for a particular purpose, etc.).
 */

use core::{
	arch::asm,
	ffi::c_void,
	ptr::null_mut,
	sync::atomic::{AtomicU32, Ordering},
};

use efi_helpers::{BS_TABLE, locate_protocol, print, println};
use nvcvm::{
	interface::{CVM_MAPPING_ASID_DEFAULT, CvmHandle, CvmMappingFlags, InterceptCode, Vpcb, c_api::*},
	status::Status,
};
use r_efi::{
	efi::{self, Event},
	protocols::mp_services,
};

use super::Page;

/// The maximum number of processors involved in the tests.
const MAX_PROCESSORS: usize = 64;
/// The maximum number of vCPUs running concurrently in the tests.
const MAX_CONCURRENT_VCPUS: usize = 4;

/// Guest-Physical Address of the code page. The guest starts at CS:F000 with CS.base=0xFFFF0000.
const CODE_GPA: u64 = 0xFFFFF000;
/// Guest-Physical Address of the page shared by the host and the vCPUs.
const SHARED_GPA: u64 = 0x3000;
/// Guest-Physical Addresses of the pages referenced by the ES segment in the migration test.
const ES_GPA: [u64; 2] = [0x4000, 0x5000];

/// The values placed in the pages referenced by the ES segment.
const ES_SIGNATURES: [u32; 2] = [0x45534130, 0x45534231];
/// The value written by the host to signal the guest in the live-signal test.
const GO_SIGNAL: u32 = 0x5A5A5A5A;
/// How many times each vCPU increments the shared counter in the contention test.
const CONTENTION_ITERATIONS: u32 = 0x100000;
/// How many loop iterations the guest waits for the host's signal before giving up.
const SIGNAL_TIMEOUT_ITERATIONS: u64 = 0x40000000;
/// Timeout of the host waiting for the guests, in microseconds.
const HOST_TIMEOUT_US: usize = 60_000_000;
/// Polling interval of the host waiting for the guests, in microseconds.
const HOST_POLL_US: usize = 100;

/// Offset of the reset vector in the code page. (CS:FFF0)
const RESET_OFFSET: usize = 0xFF0;
/// Reset vector of the guest: `jmp near 0xF000`.
static GUEST_RESET: [u8; 3] = [0xE9, 0x0D, 0xF0];

/// The guest program of the migration test.
///
/// Every iteration reports four values, each of which detects a different kind of stale cache:
/// - Port 0x20: A value read via the NPT mapping which is switched by the host. (Stale NPT translations)
/// - Port 0x21: An immediate operand patched by the host. (Stale instruction caches)
/// - Port 0x22: The rbx written by the host. (Stale GPR states)
/// - Port 0x23: A value read via the ES segment whose base is switched by the host. (Stale VMCB caches)
#[rustfmt::skip]
static MIGRATION_PROGRAM: [u8; 0x20] = [
	0x66, 0xA1, 0x00, 0x30,					// F000: mov eax,[0x3000]
	0x66, 0xE7, 0x20,						// F004: out 0x20,eax
	0x66, 0xB8, 0x00, 0x00, 0x00, 0x00,		// F007: mov eax,imm32 (patched by host)
	0x66, 0xE7, 0x21,						// F00D: out 0x21,eax
	0x66, 0x89, 0xD8,						// F010: mov eax,ebx
	0x66, 0xE7, 0x22,						// F013: out 0x22,eax
	0x26, 0x66, 0xA1, 0x00, 0x00,			// F016: mov eax,[es:0]
	0x66, 0xE7, 0x23,						// F01B: out 0x23,eax
	0xEB, 0xE0,								// F01E: jmp F000
];
/// Offset of the immediate operand patched by the host in the migration program.
const MIGRATION_IMM_OFFSET: usize = 0x9;

/// The guest program of the contention test.
///
/// Each vCPU announces its readiness, waits for the host to start all vCPUs at once,
/// then atomically increments the shared counter.
#[rustfmt::skip]
static CONTENTION_PROGRAM: [u8; 0x21] = [
	0xF0, 0x66, 0xFF, 0x06, 0x08, 0x30,		// F000: lock inc dword [0x3008]
	0x66, 0x83, 0x3E, 0x04, 0x30, 0x00,		// F006: cmp dword [0x3004],0
	0x74, 0xF8,								// F00C: je F006
	0x66, 0xB9, 0x00, 0x00, 0x10, 0x00,		// F00E: mov ecx,CONTENTION_ITERATIONS
	0xF0, 0x66, 0xFF, 0x06, 0x00, 0x30,		// F014: lock inc dword [0x3000]
	0x66, 0x49,								// F01A: dec ecx
	0x75, 0xF6,								// F01C: jnz F014
	0xE6, 0x30,								// F01E: out 0x30,al
	0xF4,									// F020: hlt
];

/// The guest program of the live-signal test.
///
/// The guest keeps incrementing a heartbeat counter until the host writes the signal.
/// The loop is bounded by ecx so that the test cannot hang forever.
#[rustfmt::skip]
static SIGNAL_PROGRAM: [u8; 0x1A] = [
	0x66, 0xFF, 0x06, 0x00, 0x30,			// F000: inc dword [0x3000]
	0x66, 0xA1, 0x04, 0x30,					// F005: mov eax,[0x3004]
	0x66, 0x3D, 0x5A, 0x5A, 0x5A, 0x5A,		// F009: cmp eax,GO_SIGNAL
	0x74, 0x06,								// F00F: je F017
	0x66, 0x49,								// F011: dec ecx
	0x75, 0xEB,								// F013: jnz F000
	0xE6, 0x41,								// F015: out 0x41,al (timeout)
	0xE6, 0x40,								// F017: out 0x40,al (signaled)
	0xF4,									// F019: hlt
];

static MIGRATION_CODE: Page = Page::filled(0xF4);
static MIGRATION_DATA: [Page; 2] = [Page::filled(0), Page::filled(0)];
static MIGRATION_ES: [Page; 2] = [Page::filled(0), Page::filled(0)];
static CONTENTION_CODE: Page = Page::filled(0xF4);
static CONTENTION_SHARED: Page = Page::filled(0);
static SIGNAL_CODE: Page = Page::filled(0xF4);
static SIGNAL_SHARED: Page = Page::filled(0);

/// Accesses a dword in a page shared with the guest.
fn dword(page: &Page, offset: usize) -> &AtomicU32
{
	unsafe { &*page.as_mut_ptr().add(offset).cast::<AtomicU32>() }
}

/// Installs the guest program and the reset vector into the code page.
fn install_program(page: &Page, program: &[u8])
{
	let code = page.bytes();
	code[..program.len()].copy_from_slice(program);
	code[RESET_OFFSET..RESET_OFFSET + GUEST_RESET.len()].copy_from_slice(&GUEST_RESET);
}

/// The result of running a vCPU until an I/O interception.
#[derive(Clone, Copy, PartialEq)]
enum IoResult
{
	/// The I/O port and the eax of the guest.
	Io(u16, u32),
	/// The vCPU is intercepted for another reason.
	Unexpected(InterceptCode),
	/// The `ncv_run_vcpu` function failed.
	RunFailed(Status),
}

impl IoResult
{
	fn describe(&self)
	{
		match self
		{
			Self::Io(port, eax) => println!("I/O port 0x{port:X}, eax=0x{eax:08X}"),
			Self::Unexpected(code) => println!("unexpected intercept code 0x{:X}", code.0),
			Self::RunFailed(st) => println!("ncv_run_vcpu failed: {st}"),
		}
	}
}

/// A vCPU being driven by the tests. All methods are safe to be called on APs. (i.e.: no console output)
struct VcpuDriver
{
	vm: CvmHandle,
	vcpu_id: u32,
	vpcb: *mut Vpcb,
}

impl VcpuDriver
{
	// The VPCB is shared with the hypervisor. Its lifetime is not bound to the driver.
	#[allow(clippy::mut_from_ref)]
	fn vpcb<'a>(&self) -> &'a mut Vpcb
	{
		unsafe { &mut *self.vpcb }
	}

	/// Runs the vCPU until an I/O interception. The guest rip is advanced past the I/O instruction.
	fn next_io(&self) -> IoResult
	{
		loop
		{
			let st = unsafe { ncv_run_vcpu(self.vm, self.vcpu_id) };
			if st != Status::SUCCESS
			{
				return IoResult::RunFailed(st);
			}
			let vpcb = self.vpcb();
			match vpcb.intercept_code
			{
				InterceptCode::SCHEDULER_EXIT => continue,
				InterceptCode::IO_INSTRUCTION =>
				{
					let port = unsafe { vpcb.exit_context.context.io }.port();
					vpcb.sync_regs.rip = vpcb.exit_context.next_rip;
					vpcb.sync_flags.set_gpr(true);
					return IoResult::Io(port, vpcb.sync_regs.rax as u32);
				}
				code => return IoResult::Unexpected(code),
			}
		}
	}
}

/// Holds all maskable interrupts pending in the Local APIC of the current processor by raising the TPR.
/// The TPR is restored on drop.
///
/// The firmware runs the APs with interrupts disabled (i.e.: `rflags.if` is cleared), but an interrupt may be pending
/// there: The firmware synchronizes the timer of the BSP to the AP on every dispatch, and the timer may fire before the
/// firmware masks it. Physical interrupts intercept the vCPU regardless of the `rflags.if` of the user hypervisor.
/// Since the AP never takes the interrupt, the vCPU would end up with endless scheduler exits without any progress.
struct InterruptHolder
{
	old_tpr: u64,
}

impl InterruptHolder
{
	/// The highest priority class. No maskable interrupts have a priority higher than this.
	const HIGHEST_PRIORITY: u64 = 0xF;

	fn new() -> Self
	{
		let old_tpr: u64;
		unsafe {
			asm!("mov {}, cr8", out(reg) old_tpr, options(nomem, nostack, preserves_flags));
			asm!("mov cr8, {}", in(reg) Self::HIGHEST_PRIORITY, options(nostack, preserves_flags));
		}
		Self { old_tpr }
	}
}

impl Drop for InterruptHolder
{
	fn drop(&mut self)
	{
		unsafe {
			asm!("mov cr8, {}", in(reg) self.old_tpr, options(nostack, preserves_flags));
		}
	}
}

/// A job dispatched to a processor.
type Job<'a> = &'a mut dyn FnMut();

unsafe extern "efiapi" fn ap_entry(arg: *mut c_void)
{
	let _holder = InterruptHolder::new();
	let job: &mut Job = unsafe { &mut *arg.cast() };
	job();
}

/// A job that runs a vCPU until an I/O interception on an AP in background.
struct RunJob<'a>
{
	driver: &'a VcpuDriver,
	result: IoResult,
}

impl<'a> RunJob<'a>
{
	fn new(driver: &'a VcpuDriver) -> Self
	{
		Self { driver, result: IoResult::RunFailed(Status::UNSUCCESSFUL) }
	}
}

unsafe extern "efiapi" fn run_job_entry(arg: *mut c_void)
{
	let _holder = InterruptHolder::new();
	let job: &mut RunJob = unsafe { &mut *arg.cast() };
	job.result = job.driver.next_io();
}

/// The processors available for the tests.
struct Processors
{
	mp: *mut mp_services::Protocol,
	bsp: usize,
	list: [usize; MAX_PROCESSORS],
	count: usize,
}

impl Processors
{
	fn new() -> Option<Self>
	{
		let mp: *mut mp_services::Protocol = match locate_protocol(mp_services::PROTOCOL_GUID)
		{
			Ok(p) => p,
			Err(st) =>
			{
				println!("[CVM MP Test] MP Services Protocol is unavailable: {st}");
				return None;
			}
		};
		let (mut total, mut enabled, mut bsp) = (0, 0, 0);
		unsafe {
			let st = ((*mp).get_number_of_processors)(mp, &raw mut total, &raw mut enabled);
			if st.is_error()
			{
				println!("[CVM MP Test] Failed to get the number of processors: {st}");
				return None;
			}
			let st = ((*mp).who_am_i)(mp, &raw mut bsp);
			if st.is_error()
			{
				println!("[CVM MP Test] Failed to identify the BSP: {st}");
				return None;
			}
		}
		let mut procs = Self { mp, bsp, list: [0; MAX_PROCESSORS], count: 0 };
		for i in 0..total
		{
			let mut info: mp_services::ProcessorInformation = unsafe { core::mem::zeroed() };
			let st = unsafe { ((*mp).get_processor_info)(mp, i, &raw mut info) };
			if !st.is_error() && info.status_flag & mp_services::PROCESSOR_ENABLED_BIT != 0 && procs.count < MAX_PROCESSORS
			{
				procs.list[procs.count] = i;
				procs.count += 1;
			}
		}
		println!("[CVM MP Test] {} of {total} processors are enabled. BSP is processor {bsp}.", procs.count);
		Some(procs)
	}

	/// Iterates the enabled APs.
	fn aps(&self) -> impl Iterator<Item = usize> + '_
	{
		self.list[..self.count].iter().copied().filter(|&p| p != self.bsp)
	}

	/// Runs a job on the specified processor and waits for its completion.
	fn run_on(&self, proc: usize, mut job: Job) -> efi::Status
	{
		if proc == self.bsp
		{
			job();
			efi::Status::SUCCESS
		}
		else
		{
			let arg: *mut Job = &raw mut job;
			unsafe { ((*self.mp).startup_this_ap)(self.mp, ap_entry, proc, null_mut(), 0, arg.cast(), null_mut()) }
		}
	}

	/// Starts a vCPU on the specified AP without waiting for its completion. \
	/// The returned event is signaled once the job completes.
	///
	/// ## Safety
	/// `job` must stay valid until the event is signaled.
	unsafe fn start_on(&self, proc: usize, job: *mut RunJob) -> Result<Event, efi::Status>
	{
		let bs = unsafe { &*BS_TABLE.load(Ordering::Relaxed) };
		let mut event: Event = null_mut();
		let st = unsafe { (bs.create_event)(0, efi::TPL_CALLBACK, None, null_mut(), &raw mut event) };
		if st.is_error()
		{
			return Err(st);
		}
		let st = unsafe { ((*self.mp).startup_this_ap)(self.mp, run_job_entry, proc, event, 0, job.cast(), null_mut()) };
		if st.is_error()
		{
			unsafe {
				(bs.close_event)(event);
			}
			return Err(st);
		}
		Ok(event)
	}
}

/// Polls until the condition holds or the timeout elapses. Returns whether the condition holds.
fn wait_until(mut cond: impl FnMut() -> bool) -> bool
{
	let bs = unsafe { &*BS_TABLE.load(Ordering::Relaxed) };
	let mut waited = 0;
	while !cond()
	{
		if waited >= HOST_TIMEOUT_US
		{
			return cond();
		}
		unsafe {
			(bs.stall)(HOST_POLL_US);
		}
		waited += HOST_POLL_US;
	}
	true
}

/// Waits for the completion of the jobs started by `Processors::start_on`. Returns whether all jobs completed.
fn wait_events(events: &[Event]) -> bool
{
	let bs = unsafe { &*BS_TABLE.load(Ordering::Relaxed) };
	let mut done = [false; MAX_CONCURRENT_VCPUS];
	let completed = wait_until(|| {
		for (i, &event) in events.iter().enumerate()
		{
			if !done[i] && unsafe { (bs.check_event)(event) } == efi::Status::SUCCESS
			{
				done[i] = true;
			}
		}
		done[..events.len()].iter().all(|&d| d)
	});
	if completed
	{
		for &event in events
		{
			unsafe {
				(bs.close_event)(event);
			}
		}
	}
	// If the jobs did not complete, the events are leaked on purpose since the APs may still signal them.
	completed
}

struct MpTester
{
	procs: Processors,
	passed: usize,
	failed: usize,
}

impl MpTester
{
	fn check(&mut self, cond: bool, what: &str) -> bool
	{
		if cond
		{
			self.passed += 1;
		}
		else
		{
			self.failed += 1;
			println!("[CVM MP Test] Check failed: {what}");
		}
		cond
	}

	/// Creates a VM with the specified code page and shared page.
	fn create_vm(&mut self, code: &Page, shared: &Page) -> Option<CvmHandle>
	{
		let mut vm = CvmHandle(u32::MAX);
		let st = unsafe { ncv_create_vm(&raw mut vm) };
		if !self.check(st == Status::SUCCESS, "create VM")
		{
			return None;
		}
		let r = CvmMappingFlags::new().with_read(true);
		let st = unsafe { ncv_set_mapping(vm, CODE_GPA, code.as_mut_ptr().cast(), 1, CVM_MAPPING_ASID_DEFAULT, r.with_execute(true)) };
		self.check(st == Status::SUCCESS, "map code page");
		let st =
			unsafe { ncv_set_mapping(vm, SHARED_GPA, shared.as_mut_ptr().cast(), 1, CVM_MAPPING_ASID_DEFAULT, r.with_write(true)) };
		self.check(st == Status::SUCCESS, "map shared page");
		Some(vm)
	}

	fn create_vcpu(&mut self, vm: CvmHandle, vcpu_id: u32) -> Option<VcpuDriver>
	{
		let mut vpcb: *mut Vpcb = null_mut();
		let st = unsafe { ncv_create_vcpu(vm, vcpu_id, &raw mut vpcb) };
		self.check(st == Status::SUCCESS, "create vCPU").then_some(VcpuDriver { vm, vcpu_id, vpcb })
	}

	fn delete_vm(&mut self, vm: CvmHandle, vcpus: u32)
	{
		for vcpu_id in 0..vcpus
		{
			let st = unsafe { ncv_delete_vcpu(vm, vcpu_id) };
			self.check(st == Status::SUCCESS, "delete vCPU");
		}
		let st = unsafe { ncv_delete_vm(vm) };
		self.check(st == Status::SUCCESS, "delete VM");
	}

	/// Migrates a vCPU among all processors in round-robin manner.
	/// Between two runs, the host changes the NPT mapping, the guest code, the GPRs and the segment base.
	///
	/// The data page and the ES base are selected by the round number, so that the processor that ran
	/// the vCPU in the previous round would hold stale translations and stale VMCB caches if NoirVisor
	/// failed to invalidate them.
	fn test_migration(&mut self)
	{
		println!("[CVM MP Test] Running migration test...");
		install_program(&MIGRATION_CODE, &MIGRATION_PROGRAM);
		for (page, sig) in MIGRATION_ES.iter().zip(ES_SIGNATURES)
		{
			dword(page, 0).store(sig, Ordering::SeqCst);
		}
		let Some(vm) = self.create_vm(&MIGRATION_CODE, &MIGRATION_DATA[0])
		else
		{
			return;
		};
		let r = CvmMappingFlags::new().with_read(true);
		for (gpa, page) in ES_GPA.iter().zip(MIGRATION_ES.iter())
		{
			let st = unsafe { ncv_set_mapping(vm, *gpa, page.as_mut_ptr().cast(), 1, CVM_MAPPING_ASID_DEFAULT, r) };
			self.check(st == Status::SUCCESS, "map ES page");
		}
		if let Some(driver) = self.create_vcpu(vm, 0)
		{
			let n = self.procs.count;
			let iterations = n * 8;
			let mut mismatches = 0;
			for i in 0..iterations
			{
				let proc = self.procs.list[i % n];
				let round = (i / n) & 1;
				let tag = i as u32;
				// Switch the NPT mapping of the data page.
				let data_value = 0x3C3C0000 ^ tag;
				dword(&MIGRATION_DATA[round], 0).store(data_value, Ordering::SeqCst);
				let st = unsafe {
					ncv_set_mapping(vm, SHARED_GPA, MIGRATION_DATA[round].as_mut_ptr().cast(), 1, CVM_MAPPING_ASID_DEFAULT, r)
				};
				if !self.check(st == Status::SUCCESS, "switch mapping of data page")
				{
					break;
				}
				// Patch the guest code.
				let imm_value = tag.wrapping_mul(0x9E3779B9) | 1;
				MIGRATION_CODE.bytes()[MIGRATION_IMM_OFFSET..MIGRATION_IMM_OFFSET + 4].copy_from_slice(&imm_value.to_le_bytes());
				// Switch the GPR and the ES segment.
				let vpcb = driver.vpcb();
				let rbx_value = 0xB0000000 | tag;
				vpcb.sync_regs.rbx = rbx_value as u64;
				vpcb.sync_regs.es.base = ES_GPA[round];
				vpcb.sync_regs.es.selector = (ES_GPA[round] >> 4) as u16;
				vpcb.sync_flags.set_gpr(true);
				vpcb.sync_flags.set_seg(true);
				let expected = [
					IoResult::Io(0x20, data_value),
					IoResult::Io(0x21, imm_value),
					IoResult::Io(0x22, rbx_value),
					IoResult::Io(0x23, ES_SIGNATURES[round]),
				];
				let mut actual = [IoResult::RunFailed(Status::UNSUCCESSFUL); 4];
				let st = self.procs.run_on(proc, &mut || {
					for result in actual.iter_mut()
					{
						*result = driver.next_io();
						if !matches!(result, IoResult::Io(..))
						{
							break;
						}
					}
				});
				if !self.check(!st.is_error(), "dispatch migration job")
				{
					println!("[CVM MP Test] Failed to dispatch the job to processor {proc}: {st}");
					break;
				}
				for (j, (e, a)) in expected.iter().zip(actual.iter()).enumerate()
				{
					if e != a
					{
						mismatches += 1;
						if mismatches <= 8
						{
							print!("[CVM MP Test] Round {i} on processor {proc}, step {j}: expected ");
							e.describe();
							print!("[CVM MP Test] ... but got ");
							a.describe();
						}
					}
				}
				if actual.iter().any(|a| !matches!(a, IoResult::Io(..)))
				{
					break;
				}
			}
			self.check(mismatches == 0, "vCPU observes host updates after migration");
			println!("[CVM MP Test] Migrated vCPU across {n} processors for {iterations} rounds with {mismatches} mismatches.");
		}
		self.delete_vm(vm, 1);
	}

	/// Runs multiple vCPUs of the same VM concurrently on different APs.
	/// All vCPUs atomically increment a shared counter. The host waits for all vCPUs to be ready
	/// and then releases them at once, so that they contend for the same cache line.
	fn test_contention(&mut self)
	{
		let vcpus = self.procs.aps().count().min(MAX_CONCURRENT_VCPUS);
		if vcpus < 2
		{
			println!("[CVM MP Test] At least 2 APs are required by the contention test. Skipping...");
			return;
		}
		println!("[CVM MP Test] Running contention test with {vcpus} vCPUs...");
		install_program(&CONTENTION_CODE, &CONTENTION_PROGRAM);
		CONTENTION_CODE.bytes()[0x10..0x14].copy_from_slice(&CONTENTION_ITERATIONS.to_le_bytes());
		let counter = dword(&CONTENTION_SHARED, 0);
		let go = dword(&CONTENTION_SHARED, 4);
		let ready = dword(&CONTENTION_SHARED, 8);
		counter.store(0, Ordering::SeqCst);
		go.store(0, Ordering::SeqCst);
		ready.store(0, Ordering::SeqCst);
		let Some(vm) = self.create_vm(&CONTENTION_CODE, &CONTENTION_SHARED)
		else
		{
			return;
		};
		let mut drivers: [Option<VcpuDriver>; MAX_CONCURRENT_VCPUS] = [const { None }; MAX_CONCURRENT_VCPUS];
		let mut created = 0;
		for (i, driver) in drivers.iter_mut().take(vcpus).enumerate()
		{
			*driver = self.create_vcpu(vm, i as u32);
			if driver.is_none()
			{
				break;
			}
			created += 1;
		}
		if created == vcpus
		{
			let mut jobs: [Option<RunJob>; MAX_CONCURRENT_VCPUS] = [const { None }; MAX_CONCURRENT_VCPUS];
			for (job, driver) in jobs.iter_mut().zip(drivers.iter())
			{
				*job = driver.as_ref().map(RunJob::new);
			}
			let mut events: [Event; MAX_CONCURRENT_VCPUS] = [null_mut(); MAX_CONCURRENT_VCPUS];
			let mut started = 0;
			for (proc, job) in self.procs.aps().zip(jobs.iter_mut().take(vcpus))
			{
				let job: *mut RunJob = job.as_mut().unwrap();
				match unsafe { self.procs.start_on(proc, job) }
				{
					Ok(event) =>
					{
						events[started] = event;
						started += 1;
					}
					Err(st) =>
					{
						println!("[CVM MP Test] Failed to start vCPU on processor {proc}: {st}");
						break;
					}
				}
			}
			// Release the vCPUs at once. Even if some vCPUs failed to start, the started vCPUs must be released.
			let all_ready = wait_until(|| ready.load(Ordering::SeqCst) as usize >= started);
			go.store(1, Ordering::SeqCst);
			self.check(started == vcpus, "start all vCPUs");
			self.check(all_ready, "all vCPUs are ready");
			// The host must observe the increments while the vCPUs are running.
			let observed = wait_until(|| counter.load(Ordering::SeqCst) != 0);
			self.check(observed, "host observes increments of running vCPUs");
			let completed = wait_events(&events[..started]);
			if self.check(completed, "all vCPUs complete")
			{
				for (i, job) in jobs.iter().take(started).enumerate()
				{
					let result = job.as_ref().unwrap().result;
					if !matches!(result, IoResult::Io(0x30, _))
					{
						print!("[CVM MP Test] vCPU {i} ended with ");
						result.describe();
						self.check(false, "vCPU ends with I/O on port 0x30");
					}
				}
				let expected = CONTENTION_ITERATIONS * started as u32;
				let actual = counter.load(Ordering::SeqCst);
				println!("[CVM MP Test] Shared counter: expected {expected}, actual {actual}.");
				self.check(actual == expected, "atomic increments from concurrent vCPUs are coherent");
			}
			else
			{
				// The vCPUs are still running. Deleting the VM would pull the memory out from under them.
				println!("[CVM MP Test] vCPUs are still running. The VM is leaked.");
				return;
			}
		}
		self.delete_vm(vm, created as u32);
	}

	/// Runs a vCPU on an AP and exchanges signals with it through memory while it is running.
	/// The guest must observe the host's write, and the host must observe the guest's writes,
	/// without any VM-Exit in between.
	fn test_live_signal(&mut self)
	{
		let Some(proc) = self.procs.aps().next()
		else
		{
			println!("[CVM MP Test] At least 1 AP is required by the live-signal test. Skipping...");
			return;
		};
		println!("[CVM MP Test] Running live-signal test on processor {proc}...");
		install_program(&SIGNAL_CODE, &SIGNAL_PROGRAM);
		let heartbeat = dword(&SIGNAL_SHARED, 0);
		let signal = dword(&SIGNAL_SHARED, 4);
		heartbeat.store(0, Ordering::SeqCst);
		signal.store(0, Ordering::SeqCst);
		let Some(vm) = self.create_vm(&SIGNAL_CODE, &SIGNAL_SHARED)
		else
		{
			return;
		};
		if let Some(driver) = self.create_vcpu(vm, 0)
		{
			let vpcb = driver.vpcb();
			vpcb.sync_regs.rcx = SIGNAL_TIMEOUT_ITERATIONS;
			vpcb.sync_flags.set_gpr(true);
			let mut job = RunJob::new(&driver);
			match unsafe { self.procs.start_on(proc, &raw mut job) }
			{
				Ok(event) =>
				{
					// Guest-to-Host: the heartbeat must keep growing.
					let first = wait_until(|| heartbeat.load(Ordering::SeqCst) != 0);
					let beat = heartbeat.load(Ordering::SeqCst);
					let growing = first && wait_until(|| heartbeat.load(Ordering::SeqCst) != beat);
					self.check(growing, "host observes heartbeat of running vCPU");
					// Host-to-Guest: the guest must observe the signal without VM-Exit.
					signal.store(GO_SIGNAL, Ordering::SeqCst);
					if self.check(wait_events(&[event]), "signaled vCPU completes")
					{
						if !self.check(job.result == IoResult::Io(0x40, GO_SIGNAL), "running vCPU observes host's signal")
						{
							print!("[CVM MP Test] The vCPU ended with ");
							job.result.describe();
						}
					}
					else
					{
						println!("[CVM MP Test] The vCPU is still running. The VM is leaked.");
						return;
					}
				}
				Err(st) =>
				{
					println!("[CVM MP Test] Failed to start vCPU on processor {proc}: {st}");
					self.check(false, "start vCPU on AP");
				}
			}
		}
		self.delete_vm(vm, 1);
	}
}

pub fn test_cvm_mp()
{
	println!("Running multi-processor CVM cases...");
	let Some(procs) = Processors::new()
	else
	{
		return;
	};
	if procs.count < 2
	{
		println!("[CVM MP Test] At least 2 processors are required. Skipping...");
		return;
	}
	let mut tester = MpTester { procs, passed: 0, failed: 0 };
	tester.test_migration();
	tester.test_live_signal();
	tester.test_contention();
	println!("[CVM MP Test] {} checks passed, {} checks failed.", tester.passed, tester.failed);
	if tester.failed == 0
	{
		println!("[CVM MP Test] All multi-processor CVM cases passed!");
	}
}
