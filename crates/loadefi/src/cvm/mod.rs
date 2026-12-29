/*
 * NoirVisor Core in Rust
 *
 * Copyright (c) Zero Tang, 2018-2026. All rights reserved.
 *
 * This file contains CVM tests for the NoirVisor UEFI loader.
 *
 * This program is distributed in the hope that it will be useful, but
 * without any warranty (no matter implied warranty or merchantability
 * or fitness for a particular purpose, etc.).
 */

use core::{arch::asm, cell::UnsafeCell, ptr::null_mut};

use efi_helpers::{DEFAULT_WATCHDOG_TIMEOUT, println, set_watchdog_timer};
use nvcvm::{
	interface::{
		CVM_EVENT_TYPE_EXTERNAL_INTERRUPT, CVM_MAPPING_ASID_DEFAULT, CVM_VCPU_OPTION_INTERCEPT_CPUID,
		CVM_VCPU_OPTION_INTERCEPT_EXCEPTIONS, CvmCapabilityFeatures, CvmHandle, CvmMappingFlags, CvmRequestedEventInformation,
		InterceptCode, Vpcb, c_api::*,
	},
	status::Status,
};

mod mp;

#[repr(C, align(4096))]
struct Page(UnsafeCell<[u8; 0x1000]>);

unsafe impl Send for Page {}
unsafe impl Sync for Page {}

impl Page
{
	const fn as_mut_ptr(&self) -> *mut u8
	{
		self.0.get().cast()
	}

	const fn filled(value: u8) -> Self
	{
		Self(UnsafeCell::new([value; 0x1000]))
	}

	#[allow(clippy::mut_from_ref)]
	fn bytes(&self) -> &mut [u8; 0x1000]
	{
		unsafe { &mut *self.0.get() }
	}
}

/// Guest-Physical Address of the two-page code mapping. The first page is data, the second page is code.
const CODE_GPA: u64 = 0xFFFFE000;
/// Guest-Physical Address of the alias of the code mapping below 1MiB. \
/// Once CS is reloaded in real mode (e.g.: by `iret`), the code is fetched from here.
const CODE_ALIAS_GPA: u64 = 0xFE000;
/// Guest-Physical Address of the page holding the IVT, the stack and the interrupt handler.
const LOW_GPA: u64 = 0;
/// Guest-Physical Address of the page initially mapped as read-only.
const RO_GPA: u64 = 0x1000;
/// Guest-Physical Address of the emulated MMIO register. It is never mapped.
const MMIO_GPA: u64 = 0x2000;

/// The signature placed in the data page.
const SIGNATURE: u32 = 0x4E6F6972;
/// The MXCSR value loaded by the guest. (Round-down, all exceptions masked)
const GUEST_MXCSR: u32 = 0x3F80;
/// The vector of the external interrupt injected into the guest.
const INTERRUPT_VECTOR: u8 = 0x20;
/// The offset of the interrupt handler in the low page.
const HANDLER_OFFSET: usize = 0x800;

// Two pages must be contiguous in host virtual memory to be mapped with a single call.
static CODE_PAGES: [Page; 2] = [Page::filled(0), Page::filled(0xF4)];
static LOW_PAGE: Page = Page::filled(0);
static RO_PAGE: Page = Page::filled(0);

/// The guest program running in real mode. It is placed at CS:F000. (i.e.: GPA 0xFFFFF000)
///
/// Each step is reported via an I/O port so that the host can verify the step.
#[rustfmt::skip]
static GUEST_PROGRAM: [u8; 0x82] = [
	0x2E, 0x66, 0xA1, 0x00, 0xE0,			// F000: mov eax,[cs:0xE000]
	0x66, 0xE7, 0x10,						// F005: out 0x10,eax
	0x66, 0xE5, 0x11,						// F008: in eax,0x11
	0x66, 0xE7, 0x12,						// F00B: out 0x12,eax
	0x66, 0x89, 0xD8,						// F00E: mov eax,ebx
	0x66, 0xE7, 0x13,						// F011: out 0x13,eax
	0x66, 0x31, 0xC0,						// F014: xor eax,eax
	0x0F, 0xA2,								// F017: cpuid
	0x66, 0xE7, 0x14,						// F019: out 0x14,eax
	0x31, 0xC0,								// F01C: xor ax,ax
	0x8E, 0xD8,								// F01E: mov ds,ax
	0x8E, 0xD0,								// F020: mov ss,ax
	0xBC, 0x00, 0x0F,						// F022: mov sp,0x0F00
	0x66, 0xC7, 0x06, 0x00, 0x10, 0xAA, 0x55, 0xAA, 0x55,	// F025: mov dword [0x1000],0x55AA55AA
	0x66, 0xA1, 0x00, 0x10,					// F02E: mov eax,[0x1000]
	0x66, 0xE7, 0x15,						// F032: out 0x15,eax
	0x66, 0xA1, 0x00, 0x20,					// F035: mov eax,[0x2000]
	0x66, 0xE7, 0x16,						// F039: out 0x16,eax
	0x0F, 0x0B,								// F03C: ud2
	0xE6, 0x17,								// F03E: out 0x17,al
	0x66, 0xA1, 0x00, 0x06,					// F040: mov eax,[0x0600]
	0x66, 0xE7, 0x18,						// F044: out 0x18,eax
	0xFB,									// F047: sti
	0x90,									// F048: nop
	0x66, 0xA1, 0x00, 0x06,					// F049: mov eax,[0x0600]
	0x66, 0xE7, 0x19,						// F04D: out 0x19,eax
	0xFA,									// F050: cli
	0xE6, 0x1A,								// F051: out 0x1A,al
	0x90,									// F053: nop
	0xFB,									// F054: sti
	0x90,									// F055: nop
	0x90,									// F056: nop
	0xFA,									// F057: cli
	0x2E, 0x0F, 0xAE, 0x16, 0x04, 0xE0,		// F058: ldmxcsr [cs:0xE004]
	0xE6, 0x1B,								// F05E: out 0x1B,al
	0x0F, 0xAE, 0x1E, 0x10, 0x06,			// F060: stmxcsr [0x0610]
	0x66, 0xA1, 0x10, 0x06,					// F065: mov eax,[0x0610]
	0x66, 0xE7, 0x1C,						// F069: out 0x1C,eax
	0x66, 0x31, 0xC9,						// F06C: xor ecx,ecx
	0x66, 0xB8, 0x03, 0x00, 0x00, 0x00,		// F06F: mov eax,3
	0x66, 0x31, 0xD2,						// F075: xor edx,edx
	0x0F, 0x01, 0xD1,						// F078: xsetbv
	0x0F, 0x01, 0xD0,						// F07B: xgetbv
	0x66, 0xE7, 0x1D,						// F07E: out 0x1D,eax
	0xF4,									// F081: hlt
];

/// The interrupt handler of the guest. It is placed at 0000:0800.
#[rustfmt::skip]
static GUEST_HANDLER: [u8; 6] = [
	0x66, 0xFF, 0x06, 0x00, 0x06,			// inc dword [0x0600]
	0xCF,									// iret
];

/// Reset vector of the guest. (CS:FFF0)
static GUEST_RESET: [u8; 3] = [0xE9, 0x0D, 0xF0]; // jmp near 0xF000

fn read_mxcsr() -> u32
{
	let mut v: u32 = 0;
	unsafe {
		asm!("stmxcsr [{}]", in(reg) &raw mut v);
	}
	v
}

struct CvmTester
{
	vm: CvmHandle,
	vpcb: *mut Vpcb,
	passed: usize,
	failed: usize,
}

impl CvmTester
{
	// The VPCB is shared with the hypervisor. Its lifetime is not bound to the tester.
	#[allow(clippy::mut_from_ref)]
	fn vpcb<'a>(&self) -> &'a mut Vpcb
	{
		unsafe { &mut *self.vpcb }
	}

	fn check(&mut self, cond: bool, what: &str)
	{
		if cond
		{
			self.passed += 1;
		}
		else
		{
			self.failed += 1;
			println!("[CVM Test] Check failed: {what}");
		}
	}

	/// Runs the vCPU until an interception other than scheduler exits occurs.
	fn run(&mut self) -> InterceptCode
	{
		loop
		{
			let st = unsafe { ncv_run_vcpu(self.vm, 0) };
			if st != Status::SUCCESS
			{
				println!("ncv_run_vcpu failed: {st}");
				return InterceptCode::SCHEDULER_BUG;
			}
			match self.vpcb().intercept_code
			{
				InterceptCode::SCHEDULER_EXIT => continue,
				code => return code,
			}
		}
	}

	/// Advances the guest rip to the next instruction.
	fn advance(&mut self)
	{
		let vpcb = self.vpcb();
		vpcb.sync_regs.rip = vpcb.exit_context.next_rip;
		vpcb.sync_flags.set_gpr(true);
	}

	/// Runs the vCPU and expects an I/O interception on the specified port. Returns the value of rax.
	fn expect_io(&mut self, port: u16) -> Option<u64>
	{
		let code = self.run();
		if code != InterceptCode::IO_INSTRUCTION
		{
			println!("[CVM Test] Expected I/O on port 0x{port:X}, but got intercept code 0x{:X}!", code.0);
			self.failed += 1;
			return None;
		}
		let vpcb = self.vpcb();
		let io = unsafe { vpcb.exit_context.context.io };
		if io.port() != port
		{
			println!("[CVM Test] Expected I/O on port 0x{port:X}, but got port 0x{:X}!", io.port());
			self.failed += 1;
			return None;
		}
		Some(vpcb.sync_regs.rax)
	}

	fn map(&self, gpa: u64, hva: *mut u8, pages: usize, flags: CvmMappingFlags) -> Status
	{
		unsafe { ncv_set_mapping(self.vm, gpa, hva.cast(), pages, CVM_MAPPING_ASID_DEFAULT, flags) }
	}

	/// Runs the guest program. Returns `None` if the program cannot proceed.
	fn run_program(&mut self) -> Option<()>
	{
		let r = CvmMappingFlags::new().with_read(true);
		let rw = r.with_write(true);
		// Rescission requested before running must be honored without entering the guest.
		self.vpcb().request_rescission = true;
		let code = self.run();
		self.check(code == InterceptCode::RESCISSION, "rescission before running");
		self.check(!self.vpcb().request_rescission, "rescission request is consumed");
		self.check(self.vpcb().sync_regs.rip == 0xFFF0, "rescinded vCPU does not execute");
		// Step 0x10: Multi-page mapping. The data page must be visible at the right GPA.
		let rax = self.expect_io(0x10)?;
		self.check(rax as u32 == SIGNATURE, "signature read from the second page of the mapping");
		// Load rbx for the guest and enable SSE and XSAVE for the guest.
		let vpcb = self.vpcb();
		vpcb.sync_regs.rbx = 0xCAFEBABE;
		vpcb.sync_regs.cr4 |= (1 << 9) | (1 << 18);
		vpcb.sync_flags.set_cr(true);
		self.advance();
		// Step 0x11: The input value must be delivered to the guest.
		self.expect_io(0x11)?;
		self.vpcb().sync_regs.rax = 0x12345678;
		self.advance();
		let rax = self.expect_io(0x12)?;
		self.check(rax as u32 == 0x12345678, "input value of in instruction");
		self.advance();
		// Step 0x13: GPRs other than rax and rsp written by the user must take effect.
		let rax = self.expect_io(0x13)?;
		self.check(rax as u32 == 0xCAFEBABE, "rbx written by user hypervisor");
		self.advance();
		// CPUID interception.
		let code = self.run();
		self.check(code == InterceptCode::CPUID_INSTRUCTION, "cpuid is intercepted");
		let vpcb = self.vpcb();
		self.check(vpcb.sync_regs.rax == 0, "cpuid leaf");
		vpcb.sync_regs.rax = 0x72696F4E;
		self.advance();
		let rax = self.expect_io(0x14)?;
		self.check(rax as u32 == 0x72696F4E, "cpuid result supplied by user hypervisor");
		self.advance();
		// Write to the read-only page.
		let code = self.run();
		self.check(code == InterceptCode::MEMORY_ACCESS, "write to read-only page is intercepted");
		let mem = unsafe { self.vpcb().exit_context.context.mem };
		self.check(mem.gpa == RO_GPA && mem.access.write() && mem.access.present(), "memory access info of read-only page");
		// Upgrade the permission. The guest re-executes the write.
		let st = self.map(RO_GPA, RO_PAGE.as_mut_ptr(), 1, rw);
		self.check(st == Status::SUCCESS, "remap read-only page as read-write");
		let rax = self.expect_io(0x15)?;
		self.check(rax as u32 == 0x55AA55AA, "value written into remapped page");
		self.check(RO_PAGE.bytes()[..4] == 0x55AA55AAu32.to_le_bytes(), "value written into host memory");
		self.advance();
		// MMIO emulation.
		let code = self.run();
		self.check(code == InterceptCode::MEMORY_ACCESS, "MMIO access is intercepted");
		let mem = unsafe { self.vpcb().exit_context.context.mem };
		self.check(mem.gpa == MMIO_GPA && !mem.access.write() && !mem.access.present(), "memory access info of MMIO");
		let vpcb = self.vpcb();
		self.check(vpcb.sync_regs.rip == 0xF035, "rip of MMIO access");
		// Emulate `mov eax,[0x2000]` (4 bytes).
		vpcb.sync_regs.rax = 0xDEADBEEF;
		vpcb.sync_regs.rip += 4;
		vpcb.sync_flags.set_gpr(true);
		let rax = self.expect_io(0x16)?;
		self.check(rax as u32 == 0xDEADBEEF, "emulated MMIO value");
		self.advance();
		// Exception interception.
		let code = self.run();
		self.check(code == InterceptCode::EXCEPTION, "#UD is intercepted");
		let exception = unsafe { self.vpcb().exit_context.context.exception };
		self.check(exception.vector == 6 && !exception.has_error_code, "exception info of #UD");
		let vpcb = self.vpcb();
		self.check(vpcb.sync_regs.rip == 0xF03C, "rip of #UD");
		// Skip the `ud2` instruction.
		vpcb.sync_regs.rip += 2;
		vpcb.sync_flags.set_gpr(true);
		// Step 0x17: Inject an external interrupt while the guest blocks interrupts.
		self.expect_io(0x17)?;
		let info = CvmRequestedEventInformation::new().with_vector(INTERRUPT_VECTOR).with_type(CVM_EVENT_TYPE_EXTERNAL_INTERRUPT);
		let st = unsafe { ncv_request_event(self.vm, 0, info, 0, 0) };
		self.check(st == Status::SUCCESS, "request external interrupt");
		let st = unsafe { ncv_request_event(self.vm, 0, info, 0, 0) };
		self.check(st == Status::EVENT_PENDING, "only one event can be pending");
		self.advance();
		// Step 0x18: The interrupt must be pending since the guest has IF=0.
		let rax = self.expect_io(0x18)?;
		let state = self.vpcb().vcpu_state;
		self.check(rax as u32 == 0, "interrupt is not delivered while IF=0");
		self.check(state.event_pending() && !state.interruptible(), "vCPU state while interrupt is pending");
		self.advance();
		// Step 0x19: The interrupt must be delivered once the guest executed sti.
		let rax = self.expect_io(0x19)?;
		let state = self.vpcb().vcpu_state;
		self.check(rax as u32 == 1, "interrupt is delivered once after sti");
		self.check(!state.event_pending(), "vCPU state after interrupt is delivered");
		self.advance();
		// Step 0x1A: Request interrupt window while the guest blocks interrupts.
		self.expect_io(0x1A)?;
		self.vpcb().request_interrupt_window = true;
		self.advance();
		let code = self.run();
		self.check(code == InterceptCode::INTERRUPT_WINDOW, "interrupt window");
		let vpcb = self.vpcb();
		self.check(vpcb.vcpu_state.interruptible(), "vCPU is interruptible upon interrupt window");
		self.check(!vpcb.request_interrupt_window, "interrupt window request is consumed");
		self.check(vpcb.sync_regs.rip == 0xF056, "rip of interrupt window");
		// Step 0x1B: The guest loaded its own MXCSR. The host MXCSR must be intact.
		let host_mxcsr = read_mxcsr();
		self.expect_io(0x1B)?;
		self.check(read_mxcsr() == host_mxcsr, "host MXCSR is isolated from the guest");
		self.advance();
		// Step 0x1C: The guest MXCSR must survive the world switch.
		let rax = self.expect_io(0x1C)?;
		self.check(rax as u32 == GUEST_MXCSR, "guest MXCSR is preserved");
		self.advance();
		// Step 0x1D: XCR0 of the guest.
		let rax = self.expect_io(0x1D)?;
		self.check(rax as u32 == 3, "guest XCR0 is updated by xsetbv");
		self.advance();
		// The program ends with hlt.
		let code = self.run();
		self.check(code == InterceptCode::HLT_INSTRUCTION, "guest program ends with hlt");
		Some(())
	}
}

/// Runs all CVM test cases.
pub fn run_tests()
{
	// CVM tests may take a long time to finish (e.g.: on emulators like QEMU TCG).
	// Disable the watchdog timer so that the firmware will not reset the system in the middle of the tests.
	let st = set_watchdog_timer(0);
	if st.is_error()
	{
		println!("Failed to disable the watchdog timer! Status=0x{:X}", st.as_usize());
	}
	test_cvm();
	mp::test_cvm_mp();
	// Re-arm the watchdog timer with the default timeout.
	let st = set_watchdog_timer(DEFAULT_WATCHDOG_TIMEOUT);
	if st.is_error()
	{
		println!("Failed to re-enable the watchdog timer! Status=0x{:X}", st.as_usize());
	}
}

fn test_cvm()
{
	println!("Running CVM cases...");
	let mut cap: CvmCapabilityFeatures = CvmCapabilityFeatures::default();
	let st = unsafe { ncv_get_capability(0, cap.as_mut_ptr()) };
	println!("ncv_get_capability: {st}");
	if st != Status::SUCCESS
	{
		println!("NoirVisor on the current system is not capable of CVM!");
		return;
	}
	// Prepare guest memory.
	let code_page = CODE_PAGES[1].bytes();
	code_page[..GUEST_PROGRAM.len()].copy_from_slice(&GUEST_PROGRAM);
	code_page[0xFF0..0xFF3].copy_from_slice(&GUEST_RESET);
	let data_page = CODE_PAGES[0].bytes();
	data_page[..4].copy_from_slice(&SIGNATURE.to_le_bytes());
	data_page[4..8].copy_from_slice(&GUEST_MXCSR.to_le_bytes());
	let low_page = LOW_PAGE.bytes();
	// IVT entry: 0000:0800
	let ivt = INTERRUPT_VECTOR as usize * 4;
	low_page[ivt..ivt + 4].copy_from_slice(&[(HANDLER_OFFSET & 0xFF) as u8, (HANDLER_OFFSET >> 8) as u8, 0, 0]);
	low_page[HANDLER_OFFSET..HANDLER_OFFSET + GUEST_HANDLER.len()].copy_from_slice(&GUEST_HANDLER);
	// Create the VM and the vCPU.
	let mut vm = CvmHandle(u32::MAX);
	let st = unsafe { ncv_create_vm(&raw mut vm) };
	println!("ncv_create_vm: {st}, handle: {}", vm.0);
	if st != Status::SUCCESS
	{
		return;
	}
	let mut vpcb: *mut Vpcb = null_mut();
	let st = unsafe { ncv_create_vcpu(vm, 0, &raw mut vpcb) };
	println!("ncv_create_vcpu: {st}, vpcb={vpcb:p}");
	let mut tester = CvmTester { vm, vpcb, passed: 0, failed: 0 };
	if st == Status::SUCCESS
	{
		let st = unsafe { ncv_create_vcpu(vm, 0, &raw mut vpcb) };
		tester.check(st == Status::VCPU_ALREADY_CREATED, "duplicate vCPU creation is rejected");
		// Set vCPU options.
		let st = unsafe { ncv_set_vcpu_option(vm, 0, CVM_VCPU_OPTION_INTERCEPT_CPUID, 1) };
		tester.check(st == Status::SUCCESS, "set cpuid interception");
		let st = unsafe { ncv_set_vcpu_option(vm, 0, CVM_VCPU_OPTION_INTERCEPT_EXCEPTIONS, (1 << 6) | (1 << 18)) };
		tester.check(st == Status::INVALID_PARAMETER, "#MC interception by user is rejected");
		let st = unsafe { ncv_set_vcpu_option(vm, 0, CVM_VCPU_OPTION_INTERCEPT_EXCEPTIONS, 1 << 6) };
		tester.check(st == Status::SUCCESS, "set #UD interception");
		let st = unsafe { ncv_set_vcpu_option(vm, 0, u32::MAX, 0) };
		tester.check(st == Status::INVALID_PARAMETER, "unknown vCPU option is rejected");
		// Map guest memory.
		let r = CvmMappingFlags::new().with_read(true);
		let st = tester.map(CODE_GPA, CODE_PAGES[0].as_mut_ptr(), 2, r.with_execute(true));
		tester.check(st == Status::SUCCESS, "map code pages");
		let st = tester.map(CODE_ALIAS_GPA, CODE_PAGES[0].as_mut_ptr(), 2, r.with_execute(true));
		tester.check(st == Status::SUCCESS, "map alias of code pages");
		let st = tester.map(LOW_GPA, LOW_PAGE.as_mut_ptr(), 1, r.with_write(true).with_execute(true));
		tester.check(st == Status::SUCCESS, "map low page");
		let st = tester.map(RO_GPA, RO_PAGE.as_mut_ptr(), 1, CvmMappingFlags::new().with_write(true));
		tester.check(st == Status::INVALID_PARAMETER, "write-only mapping is rejected");
		let st = tester.map(RO_GPA, RO_PAGE.as_mut_ptr(), 1, r);
		tester.check(st == Status::SUCCESS, "map read-only page");
		if tester.run_program().is_none()
		{
			println!("[CVM Test] The guest program is aborted at rip=0x{:X}!", tester.vpcb().sync_regs.rip);
		}
		let st = unsafe { ncv_delete_vcpu(vm, 0) };
		tester.check(st == Status::SUCCESS, "delete vCPU");
	}
	let st = unsafe { ncv_delete_vm(vm) };
	tester.check(st == Status::SUCCESS, "delete VM");
	println!("[CVM Test] {} checks passed, {} checks failed.", tester.passed, tester.failed);
	if tester.failed == 0
	{
		println!("[CVM Test] All CVM cases passed!");
	}
}
