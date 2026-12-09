/*
 * NoirVisor Core in Rust
 *
 * Copyright (c) Zero Tang, 2018-2026. All rights reserved.
 *
 * This file contains the CVM VM-Exit handlers for Intel VT-x.
 *
 * This program is distributed in the hope that it will be useful, but
 * without any warranty (no matter implied warranty or merchantability
 * or fitness for a particular purpose, etc.).
 */

use core::{
	hint::cold_path,
	slice,
	sync::atomic::{AtomicU64, Ordering},
};

use log::*;
use nvcvm::interface::{CvmMemoryAccessFlags, ExceptionExitContext, InterceptCode};

use super::{
	VtVcpu,
	custom::{CV_MSR_CSTAR, CV_MSR_KGSBASE, CV_MSR_LSTAR, CV_MSR_SFMASK, CV_MSR_STAR, VtCustomVcpu, cr4_fixed_bits},
	exit::*,
	vmcs::*,
};
use crate::{
	cvm_core::x86::{
		cpuid::{CpuidHandlerOps, StaticCpuidData, dispatch_cpuid_handler},
		msr::{MsrHandlerOps, handle_msr},
	},
	disasm::emulator::EmulatorOps,
	xpf_core::{
		asm::{misc::wbinvd, vt::*},
		nvbdk::*,
		x86::{
			crdr::{Cr0, Cr4, Xcr0},
			interrupts::*,
			msr::Efer,
		},
	},
};

/// Injects a hardware exception into the CVM guest.
fn inject_exception(vector: u8, error_code: Option<u32>)
{
	unsafe {
		inject_event(vector, EventType::HardwareException, error_code, true, 0);
	}
}

impl CpuidHandlerOps for VtCustomVcpu
{
	fn static_cpuid_data(&self) -> &StaticCpuidData
	{
		&self.state.static_cpuid
	}
}

impl EmulatorOps for VtCustomVcpu
{
	fn get_gpr(&self, gpr_index: usize) -> u64
	{
		self.gpr().read(gpr_index).unwrap()
	}

	fn set_gpr(&mut self, gpr_index: usize, value: u64)
	{
		self.gpr_mut().write(gpr_index, value);
	}

	fn get_seg_selector(&self, seg_index: usize) -> u16
	{
		vmread16(GUEST_ES_SELECTOR + (seg_index << 1)).unwrap()
	}

	fn set_seg_selector(&mut self, seg_index: usize, value: u16)
	{
		vmwrite16(GUEST_ES_SELECTOR + (seg_index << 1), value);
	}

	fn get_rip(&self) -> u64
	{
		self.cached_ctxt.rip
	}

	fn get_cr0(&self) -> Cr0
	{
		Cr0::from_bits(vmreadptr(GUEST_CR0).unwrap() as u64)
	}

	fn get_cr3(&self) -> u64
	{
		vmreadptr(GUEST_CR3).unwrap() as u64
	}

	fn get_cr4(&self) -> Cr4
	{
		Cr4::from_bits(vmreadptr(GUEST_CR4).unwrap() as u64)
	}

	fn get_efer(&self) -> Efer
	{
		Efer::from_bits(vmread64(GUEST_MSR_IA32_EFER).unwrap())
	}

	fn get_xcr0(&self) -> Xcr0
	{
		Xcr0::from_bits(self.state.xcrs.xcr0)
	}

	fn is_user_mode(&self) -> bool
	{
		self.read_cpl() == 3
	}

	fn read_gpa(&mut self, gpa: u64, value: &mut [u8]) -> usize
	{
		let mut offset: usize = 0;
		while offset < value.len()
		{
			let len = self.read_gpa_single_page(gpa + offset as u64, &mut value[offset..]);
			if len == 0
			{
				break;
			}
			offset += len;
		}
		offset
	}

	fn write_gpa(&mut self, gpa: u64, value: &[u8]) -> usize
	{
		let mut offset: usize = 0;
		while offset < value.len()
		{
			let len = self.write_gpa_single_page(gpa + offset as u64, &value[offset..]);
			if len == 0
			{
				break;
			}
			offset += len;
		}
		offset
	}

	fn set_gpa_bits64(&mut self, gpa: u64, bits: u64, ordering: Ordering) -> u64
	{
		// The processor does not set Accessed and Dirty bits in read-only memory either.
		if let Some((hpa, true, _)) = self.translate(gpa)
		{
			unsafe { AtomicU64::from_ptr(hpa as *mut u64) }.fetch_or(bits, ordering)
		}
		else
		{
			warn!("GPA 0x{gpa:X} is not mapped for atomic operations!");
			0
		}
	}
}

impl MsrHandlerOps for VtCustomVcpu
{
	fn handle_sysenter_cs(&mut self, write: bool, value: &mut u64) -> bool
	{
		if write
		{
			vmwrite32(GUEST_MSR_IA32_SYSENTER_CS, *value as u32);
		}
		else
		{
			*value = vmread32(GUEST_MSR_IA32_SYSENTER_CS).unwrap() as u64;
		}
		true
	}

	fn handle_sysenter_esp(&mut self, write: bool, value: &mut u64) -> bool
	{
		if write
		{
			vmwrite64(GUEST_MSR_IA32_SYSENTER_ESP, *value);
		}
		else
		{
			*value = vmread64(GUEST_MSR_IA32_SYSENTER_ESP).unwrap();
		}
		true
	}

	fn handle_sysenter_eip(&mut self, write: bool, value: &mut u64) -> bool
	{
		if write
		{
			vmwrite64(GUEST_MSR_IA32_SYSENTER_EIP, *value);
		}
		else
		{
			*value = vmread64(GUEST_MSR_IA32_SYSENTER_EIP).unwrap();
		}
		true
	}

	fn handle_pat(&mut self, write: bool, value: &mut u64) -> bool
	{
		if write
		{
			// Each entry must specify a valid memory type. (0, 1, 4, 5, 6 or 7)
			let valid = (0..8).all(|i| matches!((*value >> (i * 8)) & 0xFF, 0 | 1 | 4..=7));
			if !valid
			{
				return false;
			}
			vmwrite64(GUEST_MSR_IA32_PAT, *value);
		}
		else
		{
			*value = vmread64(GUEST_MSR_IA32_PAT).unwrap();
		}
		true
	}

	fn handle_efer(&mut self, write: bool, value: &mut u64) -> bool
	{
		let current = Efer::from_bits(vmread64(GUEST_MSR_IA32_EFER).unwrap());
		if !write
		{
			*value = current.into_bits();
			return true;
		}
		// Check if EFER bits are valid.
		const MASK: Efer = Efer::new().with_sce(true).with_lme(true).with_lma(true).with_nxe(true);
		let new_val = Efer::from_bits(*value);
		if (new_val.into_bits() & MASK.into_bits()) != new_val.into_bits()
		{
			// New EFER value is invalid. Throw #GP(0) back...
			return false;
		}
		// EFER.LME cannot be changed while paging is enabled.
		if self.get_cr0().pg() && new_val.lme() != current.lme()
		{
			return false;
		}
		// EFER.LMA is read-only.
		vmwrite64(GUEST_MSR_IA32_EFER, new_val.with_lma(current.lma()).into_bits());
		true
	}

	fn handle_star(&mut self, write: bool, value: &mut u64) -> bool
	{
		self.access_auto_msr(CV_MSR_STAR, write, value)
	}

	fn handle_lstar(&mut self, write: bool, value: &mut u64) -> bool
	{
		self.access_auto_msr(CV_MSR_LSTAR, write, value)
	}

	fn handle_cstar(&mut self, write: bool, value: &mut u64) -> bool
	{
		self.access_auto_msr(CV_MSR_CSTAR, write, value)
	}

	fn handle_sfmask(&mut self, write: bool, value: &mut u64) -> bool
	{
		self.access_auto_msr(CV_MSR_SFMASK, write, value)
	}

	fn handle_kgsbase(&mut self, write: bool, value: &mut u64) -> bool
	{
		self.access_auto_msr(CV_MSR_KGSBASE, write, value)
	}
}

impl VtCustomVcpu
{
	/// Accesses the MSR switched by the MSR auto-load/store lists.
	fn access_auto_msr(&mut self, index: usize, write: bool, value: &mut u64) -> bool
	{
		if write
		{
			self.msr_auto[index].data = *value;
		}
		else
		{
			*value = self.msr_auto[index].data;
		}
		true
	}

	fn read_cpl(&self) -> u8
	{
		SegmentAccessRights::from_bits(vmread32(GUEST_SS_ACCESS_RIGHTS).unwrap()).dpl() as u8
	}

	fn read_gpa_single_page(&mut self, gpa: u64, value: &mut [u8]) -> usize
	{
		let Some((hpa, _, _)) = self.translate(gpa)
		else
		{
			return 0;
		};
		let copy_size = core::cmp::min(value.len(), PAGE_SIZE - page_offset(gpa) as usize);
		let src = unsafe { slice::from_raw_parts(hpa as *const u8, copy_size) };
		value[..copy_size].copy_from_slice(src);
		copy_size
	}

	fn write_gpa_single_page(&mut self, gpa: u64, value: &[u8]) -> usize
	{
		let Some((hpa, true, _)) = self.translate(gpa)
		else
		{
			return 0;
		};
		let copy_size = core::cmp::min(value.len(), PAGE_SIZE - page_offset(gpa) as usize);
		let dest = unsafe { slice::from_raw_parts_mut(hpa as *mut u8, copy_size) };
		dest.copy_from_slice(&value[..copy_size]);
		copy_size
	}

	/// Returns the code size of the vCPU in bytes.
	fn code_size(&mut self) -> usize
	{
		let cs_ar = self.cached_ctxt.cs_ar();
		if self.get_efer().lma() && cs_ar.long_mode()
		{
			8
		}
		else if cs_ar.default_size()
		{
			4
		}
		else
		{
			2
		}
	}

	/// Switches the world to the host and reports the intercept code to the user hypervisor.
	fn exit_to_user(&mut self, host_vcpu: &mut VtVcpu, code: InterceptCode, next_rip: u64)
	{
		let vpcb = self.vpcb_mut();
		vpcb.intercept_code = code;
		vpcb.exit_context.next_rip = next_rip;
		host_vcpu.switch_world_to_host(self);
	}

	fn handle_unknown(&mut self, host_vcpu: &mut VtVcpu)
	{
		let reason = self.cached_ctxt.exit_reason.into_bits();
		error!("Unknown VM-Exit reason (0x{reason:X}) happened in CVM Guest!");
		self.exit_to_user(host_vcpu, InterceptCode::SCHEDULER_BUG, 0);
	}

	fn handle_unknown_instruction(&mut self, _host_vcpu: &mut VtVcpu)
	{
		// Emulation for the instruction is not supported yet. Inject a #UD.
		warn!("Unknown Instruction was intercepted! Exit-Reason: {}", self.cached_ctxt.exit_reason.basic_exit_reason());
		inject_exception(INVALID_OPCODE_FAULT, None);
	}

	fn handle_invalid(&mut self, host_vcpu: &mut VtVcpu)
	{
		error!("Invalid CVM Guest State! Exit-Reason: 0x{:X}", self.cached_ctxt.exit_reason.into_bits());
		self.exit_to_user(host_vcpu, InterceptCode::INVALID_STATE, 0);
	}

	fn handle_extint(&mut self, host_vcpu: &mut VtVcpu)
	{
		// The physical interrupt is not acknowledged. The subverted host will take it after the world is switched.
		// If the user hypervisor requested a rescission meanwhile, report it as a rescission.
		let code = if self.take_rescission() { InterceptCode::RESCISSION } else { InterceptCode::SCHEDULER_EXIT };
		self.exit_to_user(host_vcpu, code, 0);
	}

	fn handle_nmi(&mut self, host_vcpu: &mut VtVcpu, int_info: VmxExitInterruptionInformation)
	{
		if int_info.nmi_unblocking_due_to_iret()
		{
			// The NMI arrived while the guest's `iret` instruction unblocked virtual NMIs. Keep them blocked.
			self.cached_ctxt.get_interruptibility_mut().set_blocking_by_nmi(true);
		}
		// The NMI belongs to the physical processor. Let the subverted host handle it.
		// NMIs remain blocked after a VM-Exit due to NMI. Unblock them, or NoirVisor would never receive NMIs again.
		unsafe {
			super::ipi::unblock_nmi();
		}
		host_vcpu.take_nmi();
		self.exit_to_user(host_vcpu, InterceptCode::SCHEDULER_EXIT, 0);
	}

	/// Handles the VM-Exit due to an exception or an NMI.
	fn handle_exception_nmi(&mut self, host_vcpu: &mut VtVcpu)
	{
		let int_info = VmxExitInterruptionInformation::from_bits(vmread32(VMEXIT_INTERRUPTION_INFORMATION).unwrap());
		if int_info.interruption_type() == EventType::NonMaskableInterrupt as u32
		{
			self.handle_nmi(host_vcpu, int_info);
			return;
		}
		let vector = int_info.vector();
		if vector == MACHINE_CHECK_ABORT
		{
			// The machine check belongs to the physical processor.
			error!("Machine-Check occurred while running the CVM Guest!");
			// Return to the host and let the machine-check handler of the host process the machine check.
			self.exit_to_user(host_vcpu, InterceptCode::SCHEDULER_EXIT, 0);
			inject_exception(MACHINE_CHECK_ABORT, None);
			return;
		}
		if vector >= 32 || self.user_exception_bitmap & (1 << vector) == 0
		{
			// The user hypervisor did not request this exception. It should not be intercepted at all.
			cold_path();
			self.handle_unknown(host_vcpu);
			return;
		}
		let error_code = if int_info.error_code_valid() { Some(vmread32(VMEXIT_INTERRUPTION_ERROR_CODE).unwrap()) } else { None };
		// The #PF and #DB exceptions do not update the CR2 and DR6 of the guest. Pass them in the payload.
		let payload = match vector
		{
			PAGE_FAULT | DEBUG_FAULT_OR_TRAP => vmreadptr(VMEXIT_QUALIFICATION).unwrap() as u64,
			_ => 0,
		};
		let vpcb = self.vpcb_mut();
		vpcb.exit_context.context.exception =
			ExceptionExitContext::new(vector, error_code.is_some(), error_code.unwrap_or(0), payload);
		self.exit_to_user(host_vcpu, InterceptCode::EXCEPTION, 0);
	}

	fn handle_triple_fault(&mut self, host_vcpu: &mut VtVcpu)
	{
		error!("CVM Guest triggered a triple-fault!");
		self.exit_to_user(host_vcpu, InterceptCode::SHUTDOWN_CONDITION, 0);
	}

	fn handle_init(&mut self, host_vcpu: &mut VtVcpu)
	{
		// The INIT signal belongs to the physical processor (i.e.: the subverted host), not to the CVM guest.
		// Post the INIT signal and return to the host. It is emulated at the end of this VM-Exit.
		host_vcpu.post_init_to_self();
		self.exit_to_user(host_vcpu, InterceptCode::SCHEDULER_EXIT, 0);
	}

	fn handle_interrupt_window(&mut self, host_vcpu: &mut VtVcpu)
	{
		// The vCPU is able to accept maskable interrupts now.
		self.disarm_interrupt_window();
		let vpcb = self.vpcb_mut();
		if self.pending_event.is_some()
		{
			if self.is_injecting()
			{
				// Another event will be re-injected. Wait for the next window.
				self.arm_interrupt_window();
			}
			else
			{
				// Deliver the pending interrupt without bothering the user hypervisor.
				self.try_deliver_pending_event();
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
			let rip = self.cached_ctxt.rip;
			self.exit_to_user(host_vcpu, InterceptCode::INTERRUPT_WINDOW, rip);
		}
	}

	fn handle_nmi_window(&mut self, host_vcpu: &mut VtVcpu)
	{
		self.cached_ctxt.get_proc_ctrl1_mut().set_nmi_window_exiting(false);
		if host_vcpu.host_nmi.load(Ordering::Acquire)
		{
			// The host took an NMI right before VM-Entry. Let the subverted host handle it.
			self.exit_to_user(host_vcpu, InterceptCode::SCHEDULER_EXIT, 0);
			return;
		}
		if self.pending_event.is_some() && !self.is_injecting()
		{
			self.try_deliver_pending_event();
		}
	}

	fn handle_cpuid(&mut self, host_vcpu: &mut VtVcpu)
	{
		if self.intercept_cpuid
		{
			// The user hypervisor wants to handle the cpuid instruction.
			let next_rip = self.next_rip();
			self.exit_to_user(host_vcpu, InterceptCode::CPUID_INSTRUCTION, next_rip);
			return;
		}
		// Dispatch it to the shared cpuid handler.
		let handler_fn = dispatch_cpuid_handler(self.gpr().rax as u32);
		handler_fn(self);
		self.advance_rip();
	}

	fn handle_invd(&mut self, _host_vcpu: &mut VtVcpu)
	{
		// The invd instruction would corrupt global cache and it must thereby be intercepted.
		// Execute wbinvd to protect global cache.
		wbinvd();
		self.advance_rip();
	}

	fn handle_hlt(&mut self, host_vcpu: &mut VtVcpu)
	{
		let next_rip = self.next_rip();
		self.exit_to_user(host_vcpu, InterceptCode::HLT_INSTRUCTION, next_rip);
	}

	fn handle_io(&mut self, host_vcpu: &mut VtVcpu)
	{
		// For I/O instructions, it needs to be delivered to the user hypervisor.
		let info = IoQualification::read();
		// The address size is only reported for string instructions. Otherwise, use the code size.
		let address_width = if info.is_string()
		{
			let ins_info = vmread32(VMEXIT_INSTRUCTION_INFORMATION).unwrap();
			2 << ((ins_info >> 7) & 7)
		}
		else
		{
			self.code_size()
		};
		let vpcb = self.vpcb_mut();
		let ctxt = unsafe { &mut vpcb.exit_context.context.io };
		ctxt.set_io_type(info.is_input());
		ctxt.set_string(info.is_string());
		ctxt.set_repeat(info.is_repeat());
		ctxt.set_operand_size(info.access_size() + 1);
		ctxt.set_address_width(address_width);
		ctxt.set_port(info.port_number());
		let next_rip = self.next_rip();
		self.exit_to_user(host_vcpu, InterceptCode::IO_INSTRUCTION, next_rip);
	}

	fn emulate_msr(&mut self, write: bool)
	{
		// Dispatch it to the shared MSR handler.
		let gpr = self.gpr();
		let index = gpr.rcx as u32;
		let mut value = (gpr.rax & u32::MAX as u64) | (gpr.rdx << 32);
		if handle_msr(self, index, write, &mut value)
		{
			if !write
			{
				// The processor clears the higher 32 bits of RAX and RDX.
				let gpr = self.gpr_mut();
				gpr.rax = value & u32::MAX as u64;
				gpr.rdx = value >> 32;
			}
			// No exceptions happened. Advance the rip.
			self.advance_rip();
		}
		else
		{
			// Exception happened. Throw it into the guest.
			cold_path();
			inject_exception(GENERAL_PROTECTION_FAULT, Some(0));
		}
	}

	fn handle_rdmsr(&mut self, _host_vcpu: &mut VtVcpu)
	{
		self.emulate_msr(false);
	}

	fn handle_wrmsr(&mut self, _host_vcpu: &mut VtVcpu)
	{
		self.emulate_msr(true);
	}

	fn emulate_cr0_write(&mut self, value: u64) -> bool
	{
		let old = Cr0::from_bits(self.read_guest_cr0());
		let new = Cr0::from_bits(value);
		// Paging requires protection. CR0.NW cannot be set without CR0.CD. The upper 32 bits are reserved.
		if (new.pg() && !new.pe()) || (new.nw() && !new.cd()) || value >> 32 != 0
		{
			return false;
		}
		let mut efer = self.get_efer();
		if new.pg() != old.pg() && efer.lme()
		{
			// Enabling or disabling paging with EFER.LME set switches the long mode.
			if new.pg() && !Cr4::from_bits(self.read_guest_cr4()).pae()
			{
				// Long mode requires PAE.
				return false;
			}
			efer.set_lma(new.pg());
			vmwrite64(GUEST_MSR_IA32_EFER, efer.into_bits());
			self.update_ia32e_mode(new.pg());
		}
		self.write_guest_cr0(value);
		self.load_pdptes();
		true
	}

	fn emulate_cr4_write(&mut self, value: u64) -> bool
	{
		let (_, fixed1) = cr4_fixed_bits();
		// VMXE is not exposed to the guest. Other unsupported bits are reserved.
		if value & !fixed1 != 0 || Cr4::from_bits(value).vmxe()
		{
			return false;
		}
		// PAE cannot be cleared in long mode.
		if self.get_efer().lma() && !Cr4::from_bits(value).pae()
		{
			return false;
		}
		self.write_guest_cr4(value);
		self.load_pdptes();
		true
	}

	fn handle_cr_access(&mut self, host_vcpu: &mut VtVcpu)
	{
		let q = ControlRegisterQualification::read();
		let success = match (q.access_type(), q.cr_index())
		{
			(ControlRegisterQualification::WRITE_CR, 0) =>
			{
				let value = self.get_gpr(q.gpr_index());
				self.emulate_cr0_write(value)
			}
			(ControlRegisterQualification::WRITE_CR, 4) =>
			{
				let value = self.get_gpr(q.gpr_index());
				self.emulate_cr4_write(value)
			}
			(ControlRegisterQualification::WRITE_CR, 8) =>
			{
				// The upper bits of CR8 are reserved.
				let value = self.get_gpr(q.gpr_index());
				if value > 0xF
				{
					false
				}
				else
				{
					self.cr8 = value;
					true
				}
			}
			(ControlRegisterQualification::READ_CR, 8) =>
			{
				let cr8 = self.cr8;
				self.set_gpr(q.gpr_index(), cr8);
				true
			}
			(ControlRegisterQualification::CLTS_OP, _) =>
			{
				let cr0 = Cr0::from_bits(self.read_guest_cr0()).with_ts(false);
				self.write_guest_cr0(cr0.into_bits());
				true
			}
			(ControlRegisterQualification::LMSW_OP, _) =>
			{
				// The lmsw instruction loads PE, MP, EM and TS. It cannot clear PE.
				let old = self.read_guest_cr0();
				let data = q.lmsw_data() as u64 & 0xF;
				let value = (old & !0xE) | data | (old & 1);
				self.emulate_cr0_write(value)
			}
			_ =>
			{
				cold_path();
				error!("Unexpected CR access! Qualification: {q:?}");
				self.handle_unknown(host_vcpu);
				return;
			}
		};
		if success
		{
			self.advance_rip();
		}
		else
		{
			inject_exception(GENERAL_PROTECTION_FAULT, Some(0));
		}
	}

	fn handle_xsetbv(&mut self, host_vcpu: &mut VtVcpu)
	{
		if !self.get_cr4().osxsave()
		{
			inject_exception(INVALID_OPCODE_FAULT, None);
			return;
		}
		let gpr = self.gpr();
		let index = gpr.rcx as u32;
		let value = Xcr0::from_bits((gpr.rax & u32::MAX as u64) | (gpr.rdx << 32));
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
			inject_exception(GENERAL_PROTECTION_FAULT, Some(0));
		}
	}

	fn handle_ept_violation(&mut self, host_vcpu: &mut VtVcpu)
	{
		let gpa = vmread64(GUEST_PHYSICAL_ADDRESS).unwrap();
		let qual = EptViolationQualification::read();
		let rip = self.cached_ctxt.rip;
		trace!("CVM Guest triggered an EPT Violation! rip=0x{rip:X}, gpa=0x{gpa:X}, qualification: {qual:?}");
		if qual.nmi_unblocking_due_to_iret()
		{
			// The faulting instruction is iret, which would cause NMIs to be prematurely unblocked. Keep them blocked.
			self.cached_ctxt.get_interruptibility_mut().set_blocking_by_nmi(true);
		}
		// Intel VT-x does not provide the instruction bytes. Fetch the instruction via software.
		let mut bytes = [0u8; 15];
		let cs_base = vmreadptr(GUEST_CS_BASE).unwrap() as u64;
		let mut linear = cs_base.wrapping_add(rip);
		if self.code_size() != 8
		{
			linear &= u32::MAX as u64;
		}
		let fetched = if self.read_virt(linear, &mut bytes).is_ok() { bytes.len() } else { 0 };
		let vpcb = self.vpcb_mut();
		let ctxt = unsafe { &mut vpcb.exit_context.context.mem };
		// Copy memory-access information.
		ctxt.access.set_present(qual.is_readable() || qual.is_writable() || qual.is_executable());
		ctxt.access.set_write(qual.is_write());
		ctxt.access.set_execute(qual.is_execute());
		ctxt.access.set_guest_pt(qual.linear_address_valid() && !qual.caused_by_gpa_to_hpa());
		// Copy instruction bytes.
		ctxt.access.set_fetched_bytes(fetched);
		ctxt.instruction_bytes[..fetched].copy_from_slice(&bytes[..fetched]);
		// GPA of the violation.
		ctxt.gpa = gpa;
		// Decode instruction. (Not implemented yet)
		ctxt.flags = CvmMemoryAccessFlags::new();
		// Switch the world to host to handle it.
		self.exit_to_user(host_vcpu, InterceptCode::MEMORY_ACCESS, 0);
	}

	/// Re-injects the event whose delivery was interrupted by the VM-Exit. Call this method before handling the VM-Exit.
	pub(super) fn handle_idt_vectoring(&mut self)
	{
		let idt_vec_info = VmxIdtVectoringInformation::from_bits(vmread32(IDT_VECTORING_INFORMATION).unwrap());
		if idt_vec_info.valid()
		{
			vmwrite32(VMENTRY_INTERRUPTION_INFORMATION_FIELD, idt_vec_info.into_bits());
			if idt_vec_info.error_code_valid()
			{
				vmwrite32(VMENTRY_EXCEPTION_ERROR_CODE, vmread32(IDT_VECTORING_ERROR_CODE).unwrap());
			}
			// Software interrupts and software exceptions require the instruction length.
			let t = idt_vec_info.interruption_type();
			if t == EventType::SoftwareInterrupt as u32
				|| t == EventType::PrivilegedSoftwareException as u32
				|| t == EventType::SoftwareException as u32
			{
				let len = self.cached_ctxt.exit_instruction_length();
				vmwrite32(VMENTRY_INSTRUCTION_LENGTH, len);
			}
		}
	}
}

pub(super) type VtCvExitHandler = fn(cvcpu: &mut VtCustomVcpu, host_vcpu: &mut VtVcpu);

const VT_CV_MAXIMUM_CODE: usize = 80;

static VT_CVEXIT_HANDLERS: [VtCvExitHandler; VT_CV_MAXIMUM_CODE] = {
	let mut x: [VtCvExitHandler; VT_CV_MAXIMUM_CODE] = [VtCustomVcpu::handle_unknown; VT_CV_MAXIMUM_CODE];
	const fn set(array: &mut [VtCvExitHandler], code: u32, f: VtCvExitHandler)
	{
		array[code as usize] = f;
	}
	set(&mut x, INTERCEPTED_EXCEPTION_NMI, VtCustomVcpu::handle_exception_nmi);
	set(&mut x, INTERCEPTED_EXTERNAL_INTERRUPT, VtCustomVcpu::handle_extint);
	set(&mut x, INTERCEPTED_TRIPLE_FAULT, VtCustomVcpu::handle_triple_fault);
	set(&mut x, INTERCEPTED_INIT_SIGNAL, VtCustomVcpu::handle_init);
	set(&mut x, INTERCEPTED_INTERRUPT_WINDOW, VtCustomVcpu::handle_interrupt_window);
	set(&mut x, INTERCEPTED_NMI_WINDOW, VtCustomVcpu::handle_nmi_window);
	set(&mut x, INTERCEPTED_CPUID, VtCustomVcpu::handle_cpuid);
	set(&mut x, INTERCEPTED_GETSEC, VtCustomVcpu::handle_unknown_instruction);
	set(&mut x, INTERCEPTED_HLT, VtCustomVcpu::handle_hlt);
	set(&mut x, INTERCEPTED_INVD, VtCustomVcpu::handle_invd);
	set(&mut x, INTERCEPTED_RSM, VtCustomVcpu::handle_unknown_instruction);
	// VMX instructions are not virtualized for CVM guests.
	let mut code = INTERCEPTED_VMCALL;
	while code <= INTERCEPTED_VMXON
	{
		set(&mut x, code, VtCustomVcpu::handle_unknown_instruction);
		code += 1;
	}
	set(&mut x, INTERCEPTED_INVEPT, VtCustomVcpu::handle_unknown_instruction);
	set(&mut x, INTERCEPTED_INVVPID, VtCustomVcpu::handle_unknown_instruction);
	set(&mut x, INTERCEPTED_VMFUNC, VtCustomVcpu::handle_unknown_instruction);
	set(&mut x, INTERCEPTED_CR_ACCESS, VtCustomVcpu::handle_cr_access);
	set(&mut x, INTERCEPTED_IO, VtCustomVcpu::handle_io);
	set(&mut x, INTERCEPTED_RDMSR, VtCustomVcpu::handle_rdmsr);
	set(&mut x, INTERCEPTED_WRMSR, VtCustomVcpu::handle_wrmsr);
	set(&mut x, INVALID_GUEST_STATE, VtCustomVcpu::handle_invalid);
	set(&mut x, MSR_LOADING_FAILURE, VtCustomVcpu::handle_invalid);
	set(&mut x, MACHINE_CHECK_AT_ENTRY, VtCustomVcpu::handle_invalid);
	set(&mut x, EPT_VIOLATION, VtCustomVcpu::handle_ept_violation);
	set(&mut x, INTERCEPTED_XSETBV, VtCustomVcpu::handle_xsetbv);
	x
};

#[inline]
pub(super) fn dispatch_cvexit_handler(exit_reason: VmxExitReason) -> VtCvExitHandler
{
	match VT_CVEXIT_HANDLERS.get(exit_reason.basic_exit_reason() as usize)
	{
		Some(f) => *f,
		None => VtCustomVcpu::handle_unknown,
	}
}
