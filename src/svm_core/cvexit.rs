/*
 * NoirVisor Core in Rust
 *
 * Copyright (c) Zero Tang, 2018-2026. All rights reserved.
 *
 * This file contains the CVM VM-Exit handlers for AMD-V.
 *
 * This program is distributed in the hope that it will be useful, but
 * without any warranty (no matter implied warranty or merchantability
 * or fitness for a particular purpose, etc.).
 */

use core::hint::cold_path;

use log::{error, trace};
use nvcvm::interface::{CvmMemoryAccessFlags, ExceptionExitContext, InterceptCode};

use crate::{
	cvm_core::x86::{
		cpuid::{CpuidHandlerOps, StaticCpuidData, dispatch_cpuid_handler},
		msr::handle_msr,
	},
	disasm::emulator::EmulatorOps,
	svm_core::{
		SvmHypervisor, SvmVcpu, VmcbOps,
		custom::SvmCustomVcpu,
		exit::*,
		npt::NptFaultCode,
		vmcb::{CrInterceptInformation, IoInterceptInformation},
	},
	xpf_core::{
		asm::misc::wbinvd,
		x86::{
			crdr::{Cr4, Xcr0},
			interrupts::*,
		},
	},
};

impl CpuidHandlerOps for SvmCustomVcpu
{
	fn static_cpuid_data(&self) -> &StaticCpuidData
	{
		&self.state.static_cpuid
	}
}

impl SvmCustomVcpu
{
	fn handle_unknown(&mut self, host_vcpu: &mut SvmVcpu)
	{
		error!("Unknown VM-Exit reason (0x{:X}) happened in CVM Guest!", self.read_exit_code());
		unsafe {
			(*self.vpcb).intercept_code = InterceptCode::SCHEDULER_BUG;
		}
		host_vcpu.switch_world_to_host(self);
	}

	fn handle_unknown_instruction(&mut self, _host_vcpu: &mut SvmVcpu)
	{
		// Emulation for the instruction is not supported yet. Inject a #UD.
		error!("Unknown Instruction was intercepted! Interception-Code: 0x{:X}", self.read_exit_code());
		self.inject_event(INVALID_OPCODE_FAULT, EventType::HardwareException, None, true);
	}

	fn handle_invalid(&mut self, host_vcpu: &mut SvmVcpu)
	{
		error!("Invalid CVM Guest State!");
		unsafe {
			(*self.vpcb).intercept_code = InterceptCode::INVALID_STATE;
		}
		host_vcpu.switch_world_to_host(self);
	}

	fn handle_cr4_read(&mut self, host_vcpu: &mut SvmVcpu)
	{
		let info = CrInterceptInformation::from_bits(self.read_exit_info1());
		if info.is_mov_cr()
		{
			// The CR4's MCE bit must always be set and should be shadowed to the guest.
			self.set_gpr(info.gpr_index(), self.read_cr4().with_mce(self.shadow_bits.mce()).into_bits());
			self.advance_rip();
		}
		else
		{
			// This is virtually impossible to happen.
			cold_path();
			error!("The CR4 is not accessed via regular mov cr instruction!");
			unsafe {
				(*self.vpcb).intercept_code = InterceptCode::SCHEDULER_BUG;
			}
			host_vcpu.switch_world_to_host(self);
		}
	}

	fn handle_cr4_write(&mut self, host_vcpu: &mut SvmVcpu)
	{
		let info = CrInterceptInformation::from_bits(self.read_exit_info1());
		if info.is_mov_cr()
		{
			// The CR4's MCE bit must always be set and should be shadowed to the guest.
			let new_cr4 = Cr4::from_bits(self.get_gpr(info.gpr_index()));
			self.shadow_bits.set_mce(new_cr4.mce());
			self.write_cr4(new_cr4.with_mce(true));
			self.advance_rip();
		}
		else
		{
			// This is virtually impossible to happen.
			cold_path();
			error!("The CR4 is not accessed via regular mov cr instruction!");
			unsafe {
				(*self.vpcb).intercept_code = InterceptCode::SCHEDULER_BUG;
			}
			host_vcpu.switch_world_to_host(self);
		}
	}

	fn handle_physintr(&mut self, host_vcpu: &mut SvmVcpu)
	{
		// If the user hypervisor requested a rescission meanwhile, report it as a rescission.
		let code = if self.take_rescission() { InterceptCode::RESCISSION } else { InterceptCode::SCHEDULER_EXIT };
		self.vpcb_mut().intercept_code = code;
		host_vcpu.switch_world_to_host(self);
	}

	fn handle_vintr(&mut self, host_vcpu: &mut SvmVcpu)
	{
		// The vCPU is able to accept maskable interrupts now.
		self.disarm_interrupt_window();
		let vpcb = self.vpcb_mut();
		if let Some((event, payload)) = self.pending_event
		{
			if self.read_exit_int_info().valid()
			{
				// Another event will be re-injected. Wait for the next window.
				self.arm_interrupt_window();
			}
			else
			{
				// Deliver the pending interrupt without bothering the user hypervisor.
				self.inject_requested_event(event, payload);
				self.pending_event = None;
				if vpcb.request_interrupt_window
				{
					self.arm_interrupt_window();
				}
			}
		}
		else if vpcb.request_interrupt_window
		{
			// The user hypervisor requested the interrupt window. The request is consumed.
			vpcb.request_interrupt_window = false;
			vpcb.intercept_code = InterceptCode::INTERRUPT_WINDOW;
			vpcb.exit_context.next_rip = self.read_rip();
			host_vcpu.switch_world_to_host(self);
		}
	}

	/// Reports the intercepted exception to the user hypervisor.
	fn report_exception(&mut self, host_vcpu: &mut SvmVcpu, error_code: Option<u32>, payload: u64)
	{
		let vector = (self.read_exit_code() - INTERCEPTED_EXCEPTIONS) as u8;
		if self.user_exception_bitmap & (1 << vector) == 0
		{
			// The user hypervisor did not request this exception. It should not be intercepted at all.
			cold_path();
			self.handle_unknown(host_vcpu);
			return;
		}
		let vpcb = self.vpcb_mut();
		vpcb.intercept_code = InterceptCode::EXCEPTION;
		vpcb.exit_context.next_rip = 0;
		vpcb.exit_context.context.exception =
			ExceptionExitContext::new(vector, error_code.is_some(), error_code.unwrap_or(0), payload);
		host_vcpu.switch_world_to_host(self);
	}

	/// Handles intercepted exceptions that do not push an error code.
	fn handle_exception_no_error_code(&mut self, host_vcpu: &mut SvmVcpu)
	{
		// The #DB exception does not update the DR6 of the guest. Pass it in the payload.
		let payload = if self.read_exit_code() == INTERCEPTED_DB_EXCEPTION { self.read_dr6().into_bits() } else { 0 };
		self.report_exception(host_vcpu, None, payload);
	}

	/// Handles intercepted exceptions that push an error code.
	fn handle_exception_error_code(&mut self, host_vcpu: &mut SvmVcpu)
	{
		let error_code = self.read_exit_info1() as u32;
		// The #PF exception does not update the CR2 of the guest. Pass it in the payload.
		let payload = if self.read_exit_code() == INTERCEPTED_PF_EXCEPTION { self.read_exit_info2() } else { 0 };
		self.report_exception(host_vcpu, Some(error_code), payload);
	}

	/// Handles the #SX exception. The INIT signal sent to this processor is redirected as #SX.
	fn handle_sx(&mut self, host_vcpu: &mut SvmVcpu)
	{
		let err_code = self.read_exit_info1() as u32;
		if err_code != 1
		{
			cold_path();
			error!("#SX error code is not 1! (actual: 0x{err_code:X})");
			self.handle_unknown(host_vcpu);
			return;
		}
		// The INIT signal belongs to the physical processor (i.e.: the subverted host), not to the CVM guest.
		// Post the INIT signal and return to the host. It is emulated at the end of this VM-Exit.
		let hv: &SvmHypervisor = unsafe { &*host_vcpu.hypervisor.cast() };
		if let Some(mb) = hv.ipi_mailboxes.get(host_vcpu.vcpu_id as usize)
		{
			mb.post_init();
		}
		self.vpcb_mut().intercept_code = InterceptCode::SCHEDULER_EXIT;
		host_vcpu.switch_world_to_host(self);
	}

	/// Handles the #MC exception. The machine check belongs to the physical processor.
	fn handle_mc(&mut self, host_vcpu: &mut SvmVcpu)
	{
		error!("Machine-Check occurred while running the CVM Guest!");
		// Return to the host and let the machine-check handler of the host process the machine check.
		self.vpcb_mut().intercept_code = InterceptCode::SCHEDULER_EXIT;
		host_vcpu.switch_world_to_host(self);
		host_vcpu.inject_event(MACHINE_CHECK_ABORT, EventType::HardwareException, None, true);
	}

	fn handle_nmi(&mut self, host_vcpu: &mut SvmVcpu)
	{
		unsafe {
			(*self.vpcb).intercept_code = InterceptCode::SCHEDULER_EXIT;
		}
		host_vcpu.switch_world_to_host(self);
	}

	fn handle_smi(&mut self, host_vcpu: &mut SvmVcpu)
	{
		unsafe {
			(*self.vpcb).intercept_code = InterceptCode::SCHEDULER_EXIT;
		}
		host_vcpu.switch_world_to_host(self);
	}

	fn handle_cpuid(&mut self, host_vcpu: &mut SvmVcpu)
	{
		if self.intercept_cpuid
		{
			// The user hypervisor wants to handle the cpuid instruction.
			let vpcb = self.vpcb_mut();
			vpcb.intercept_code = InterceptCode::CPUID_INSTRUCTION;
			vpcb.exit_context.next_rip = self.read_next_rip();
			host_vcpu.switch_world_to_host(self);
			return;
		}
		// Dispatch it to the shared cpuid handler.
		let handler_fn = dispatch_cpuid_handler(self.read_rax() as u32);
		handler_fn(self);
		// The cpuid instruction never throws exception.
		// Note: while cpuid could be disabled for user mode by HWCR, we do not support HWCR yet.
		self.advance_rip();
	}

	fn handle_invd(&mut self, _host_vcpu: &mut SvmVcpu)
	{
		// The invd instruction would corrupt global cache and it must thereby be intercepted.
		// Execute wbinvd to protect global cache.
		wbinvd();
		self.advance_rip();
	}

	fn handle_hlt(&mut self, host_vcpu: &mut SvmVcpu)
	{
		let vpcb = unsafe { &mut *self.vpcb };
		vpcb.intercept_code = InterceptCode::HLT_INSTRUCTION;
		vpcb.exit_context.next_rip = self.read_next_rip();
		host_vcpu.switch_world_to_host(self);
	}

	fn handle_io(&mut self, host_vcpu: &mut SvmVcpu)
	{
		// For I/O instructions, it needs to be delivered to the user hypervisor.
		let vpcb = unsafe { &mut *self.vpcb };
		vpcb.intercept_code = InterceptCode::IO_INSTRUCTION;
		vpcb.exit_context.next_rip = self.read_next_rip();
		// Save the exit information for user hypervisor to handle.
		let ctxt = unsafe { &mut vpcb.exit_context.context.io };
		let info = IoInterceptInformation::from_bits(self.read_exit_info1());
		ctxt.set_io_type(info.r#type());
		ctxt.set_string(info.string());
		ctxt.set_repeat(info.repeat());
		ctxt.set_operand_size(info.op_size());
		ctxt.set_address_width(info.addr_width() << 1);
		ctxt.set_port(info.port());
		// Switch the world to host in order to handle the I/O instruction.
		host_vcpu.switch_world_to_host(self);
	}

	fn handle_msr(&mut self, _host_vcpu: &mut SvmVcpu)
	{
		// Dispatch it to the shared MSR handler.
		let index = self.state.gpr.rcx as u32;
		let write = self.read_exit_info1() != 0;
		let mut value = (self.state.gpr.rax & u32::MAX as u64) | (self.state.gpr.rdx << 32);
		if handle_msr(self, index, write, &mut value)
		{
			if !write
			{
				// The processor clears the higher 32 bits of RAX and RDX.
				self.state.gpr.rax = value & u32::MAX as u64;
				self.state.gpr.rdx = value >> 32;
			}
			// No exceptions happened. Advance the rip.
			self.advance_rip();
		}
		else
		{
			// Exception happened. Throw it into the guest.
			cold_path();
			self.inject_event(GENERAL_PROTECTION_FAULT, EventType::HardwareException, Some(0), true);
		}
	}

	fn handle_xsetbv(&mut self, host_vcpu: &mut SvmVcpu)
	{
		if !self.read_cr4().osxsave()
		{
			self.inject_event(INVALID_OPCODE_FAULT, EventType::HardwareException, None, true);
			return;
		}
		let index = self.state.gpr.rcx as u32;
		let value = Xcr0::from_bits((self.state.gpr.rax & u32::MAX as u64) | (self.state.gpr.rdx << 32));
		// Only the components managed by the hypervisor (i.e.: those in host XCR0) can be enabled.
		let supported = host_vcpu.get_stack_top().host_xcr0;
		// x87 must be enabled in xcr0 in whatever circumstances.
		let mut valid = index == 0 && self.read_cpl() == 0 && value.x87();
		// SSE must be enabled when AVX is enabled.
		valid &= !value.avx() || value.sse();
		// Unsupported bits must be cleared.
		valid &= value.into_bits() & !supported == 0;
		if valid
		{
			self.state.xcrs.xcr0 = value.into_bits();
			// The assembly part loads the guest XCR0 from the stack top.
			host_vcpu.get_stack_top_mut().guest_xcr0 = value.into_bits();
			self.advance_rip();
		}
		else
		{
			self.inject_event(GENERAL_PROTECTION_FAULT, EventType::HardwareException, Some(0), true);
		}
	}

	fn handle_shutdown(&mut self, host_vcpu: &mut SvmVcpu)
	{
		error!("CVM Guest triggered a triple-fault!");
		unsafe {
			(*self.vpcb).intercept_code = InterceptCode::SHUTDOWN_CONDITION;
		}
		host_vcpu.switch_world_to_host(self);
	}

	fn handle_npf(&mut self, host_vcpu: &mut SvmVcpu)
	{
		let err_code = NptFaultCode::from_bits(self.read_exit_info1());
		let gpa = self.read_exit_info2();
		let rip = self.read_rip();
		trace!("CVM Guest triggered an #NPF! rip=0x{rip:X}, gpa=0x{gpa:X}, reason: {err_code}");
		let vpcb = unsafe { &mut *self.vpcb };
		vpcb.intercept_code = InterceptCode::MEMORY_ACCESS;
		vpcb.exit_context.next_rip = 0;
		let ctxt = unsafe { &mut vpcb.exit_context.context.mem };
		// Copy memory-access information.
		ctxt.access.set_present(err_code.present());
		ctxt.access.set_write(err_code.write());
		ctxt.access.set_execute(err_code.code_fetch());
		ctxt.access.set_guest_pt(err_code.translate_page_table());
		// Copy instruction bytes.
		let bytes_count = self.read_fetched_bytes_count() as usize;
		ctxt.access.set_fetched_bytes(bytes_count);
		ctxt.instruction_bytes[..bytes_count].copy_from_slice(&self.ref_fetched_bytes()[..bytes_count]);
		// GPA of #NPF.
		ctxt.gpa = gpa;
		// Decode instruction. (Not implemented yet)
		ctxt.flags = CvmMemoryAccessFlags::new();
		// Switch the world to host to handle it.
		host_vcpu.switch_world_to_host(self);
	}

	pub(super) fn handle_idt_vectoring(&mut self)
	{
		let idt_vectoring = self.read_exit_int_info();
		if idt_vectoring.valid()
		{
			self.write_event_injection(idt_vectoring);
		}
	}
}

pub(super) type SvmCvExitHandler = fn(cvcpu: &mut SvmCustomVcpu, host_vcpu: &mut SvmVcpu);

pub(super) static SVM_CVEXIT_HANDLER_GROUP1: [SvmCvExitHandler; SVM_MAXIMUM_CODE1] = {
	let mut x: [SvmCvExitHandler; SVM_MAXIMUM_CODE1] = [SvmCustomVcpu::handle_unknown; SVM_MAXIMUM_CODE1];
	const fn set(array: &mut [SvmCvExitHandler], code: i64, f: SvmCvExitHandler)
	{
		array[code as usize] = f;
	}
	set(&mut x, INTERCEPTED_CR4_READ, SvmCustomVcpu::handle_cr4_read);
	set(&mut x, INTERCEPTED_CR4_WRITE, SvmCustomVcpu::handle_cr4_write);
	set(&mut x, INTERCEPTED_INTERRUPT, SvmCustomVcpu::handle_physintr);
	set(&mut x, INTERCEPTED_NMI, SvmCustomVcpu::handle_nmi);
	set(&mut x, INTERCEPTED_SMI, SvmCustomVcpu::handle_smi);
	set(&mut x, INTERCEPTED_CPUID, SvmCustomVcpu::handle_cpuid);
	set(&mut x, INTERCEPTED_RSM, SvmCustomVcpu::handle_unknown_instruction);
	set(&mut x, INTERCEPTED_INVD, SvmCustomVcpu::handle_invd);
	set(&mut x, INTERCEPTED_HLT, SvmCustomVcpu::handle_hlt);
	set(&mut x, INTERCEPTED_INVLPGA, SvmCustomVcpu::handle_unknown_instruction);
	set(&mut x, INTERCEPTED_IO, SvmCustomVcpu::handle_io);
	set(&mut x, INTERCEPTED_MSR, SvmCustomVcpu::handle_msr);
	set(&mut x, INTERCEPTED_SHUTDOWN, SvmCustomVcpu::handle_shutdown);
	set(&mut x, INTERCEPTED_VMRUN, SvmCustomVcpu::handle_unknown_instruction);
	set(&mut x, INTERCEPTED_VMMCALL, SvmCustomVcpu::handle_unknown_instruction);
	set(&mut x, INTERCEPTED_VMLOAD, SvmCustomVcpu::handle_unknown_instruction);
	set(&mut x, INTERCEPTED_VMSAVE, SvmCustomVcpu::handle_unknown_instruction);
	set(&mut x, INTERCEPTED_STGI, SvmCustomVcpu::handle_unknown_instruction);
	set(&mut x, INTERCEPTED_CLGI, SvmCustomVcpu::handle_unknown_instruction);
	set(&mut x, INTERCEPTED_SKINIT, SvmCustomVcpu::handle_unknown_instruction);
	set(&mut x, INTERCEPTED_XSETBV, SvmCustomVcpu::handle_xsetbv);
	set(&mut x, INTERCEPTED_VINTR, SvmCustomVcpu::handle_vintr);
	// Exceptions requested by the user hypervisor.
	let mut i = 0;
	while i < 32
	{
		set(&mut x, INTERCEPTED_EXCEPTIONS + i, SvmCustomVcpu::handle_exception_no_error_code);
		i += 1;
	}
	set(&mut x, INTERCEPTED_DF_EXCEPTION, SvmCustomVcpu::handle_exception_error_code);
	set(&mut x, INTERCEPTED_TS_EXCEPTION, SvmCustomVcpu::handle_exception_error_code);
	set(&mut x, INTERCEPTED_NP_EXCEPTION, SvmCustomVcpu::handle_exception_error_code);
	set(&mut x, INTERCEPTED_SS_EXCEPTION, SvmCustomVcpu::handle_exception_error_code);
	set(&mut x, INTERCEPTED_GP_EXCEPTION, SvmCustomVcpu::handle_exception_error_code);
	set(&mut x, INTERCEPTED_PF_EXCEPTION, SvmCustomVcpu::handle_exception_error_code);
	set(&mut x, INTERCEPTED_AC_EXCEPTION, SvmCustomVcpu::handle_exception_error_code);
	set(&mut x, INTERCEPTED_CP_EXCEPTION, SvmCustomVcpu::handle_exception_error_code);
	set(&mut x, INTERCEPTED_VC_EXCEPTION, SvmCustomVcpu::handle_exception_error_code);
	// Exceptions intercepted for scheduler's sake.
	set(&mut x, INTERCEPTED_MC_EXCEPTION, SvmCustomVcpu::handle_mc);
	set(&mut x, INTERCEPTED_SX_EXCEPTION, SvmCustomVcpu::handle_sx);
	x
};

pub(super) static SVM_CVEXIT_HANDLER_GROUP2: [SvmCvExitHandler; SVM_MAXIMUM_CODE2] = {
	let mut x: [SvmCvExitHandler; SVM_MAXIMUM_CODE2] = [SvmCustomVcpu::handle_unknown; SVM_MAXIMUM_CODE2];
	x[(NESTED_PAGE_FAULT - 0x400) as usize] = SvmCustomVcpu::handle_npf;
	x
};

pub(super) static SVM_CVEXIT_HANDLER_NEGATIVE_GROUP: [SvmCvExitHandler; SVM_MAXIMUM_NEGATIVE] = {
	let mut x: [SvmCvExitHandler; SVM_MAXIMUM_NEGATIVE] = [SvmCustomVcpu::handle_unknown; SVM_MAXIMUM_NEGATIVE];
	x[!INVALID_GUEST_STATE as usize] = SvmCustomVcpu::handle_invalid;
	x
};

pub(super) static SVM_CVEXIT_HANDLER_GROUPS: [&[SvmCvExitHandler]; SVM_MAXIMUM_NEGATIVE] =
	[&SVM_CVEXIT_HANDLER_GROUP1, &SVM_CVEXIT_HANDLER_GROUP2, &[], &[]];

#[inline]
pub(super) fn dispatch_cvexit_handler(code: i64) -> SvmCvExitHandler
{
	if code < 0
	{
		cold_path();
		let index = !code as usize;
		SVM_CVEXIT_HANDLER_NEGATIVE_GROUP.get(index).copied().unwrap_or(SvmCustomVcpu::handle_unknown)
	}
	else
	{
		let group: usize = (code as usize) >> 10;
		match SVM_CVEXIT_HANDLER_GROUPS.get(group)
		{
			Some(&g) =>
			{
				let index: usize = (code as usize) & 0x3FF;
				g.get(index).copied().unwrap_or(SvmCustomVcpu::handle_unknown)
			}
			None => SvmCustomVcpu::handle_unknown,
		}
	}
}
