/*
 * NoirVisor Core in Rust
 *
 * Copyright (c) Zero Tang, 2018-2026. All rights reserved.
 *
 * This file is the Intel VT-x driver of NoirVisor Core in Rust.
 *
 * This program is distributed in the hope that it will be useful, but
 * without any warranty (no matter implied warranty or merchantability
 * or fitness for a particular purpose, etc.).
 */

use alloc::vec::Vec;
use bitfield_struct::bitfield;
use core::{
	arch::{global_asm, x86_64::_xgetbv},
	ffi::c_void,
	ptr::null_mut,
	sync::atomic::{AtomicBool, Ordering},
};
use nvcvm::interface::CvmHandle;
use static_collections::{bitmap::RefBitmap, vec::StaticVec};

use crate::*;
use cvm_core::x86::cpuid::StaticCpuidData;
use drv_core::{
	iommu::{IommuOps, create_iommu},
	lapic::{lapic_update_mode, lapic_write_icr},
};
use ept::VtEptManager;
use ia32::msr::*;
use mshv_core::{MshvVcpuContext, MshvVcpuOps};
use vmcs::*;
use xpf_core::{
	asm::{crdr::*, msr::*, seg::*, vt::*},
	hv_host::x86::{
		HostProcessor, HostSystem, PerCpuGsState,
		ipi::{IpiMailbox, LapicRegion},
	},
	intflt::InterruptSpace,
	ioflt::IoAddressSpace,
	nvbdk::*,
	rmt::ReverseMappingTableRoot,
	x86::{
		apic::*,
		caching::MEMORY_TYPE_WB,
		crdr::*,
		descriptors::{SELECTOR_RPLTI_MASK, SegmentFlags},
		interrupts::InterruptStackFrameWithErrorCode,
		msr::{MSR_APIC_BASE, MSR_CSTAR, MSR_KERNEL_GS_BASE, MSR_LSTAR, MSR_SFMASK, MSR_STAR, MSR_X2APIC_ICR},
		xstate::BoxedXState,
	},
};

#[allow(dead_code)]
pub(crate) mod ia32;
#[macro_use]
#[allow(dead_code)]
mod vmcs;
#[allow(dead_code)]
mod decode;
#[allow(dead_code)]
mod ept;
#[allow(dead_code)]
mod exit;
mod hvcall;
mod ipi;

#[bitfield(u32)]
pub struct VtStackContextFlags
{
	/// If set, use vmlaunch upon next VM-Entry. Otherwise, use vmresume.
	pub use_vmlaunch: bool,
	#[bits(28)]
	rsvd: u32,
	/// If set, the available context is specified in `request_full_context` field. \
	/// If reset, this is phase 1 and only volatile registers are available.
	pub in_phase2: bool,
	/// If Phase I cannot handle this VM-Exit, go to Phase II so that more contexts are available.
	/// - 0: Phase I can handle this VM-Exit. No need to go to Phase II.
	/// - 1: Phase I cannot handle this VM-Exit. It requires all GPRs in Phase II.
	/// - 2: Phase I cannot handle this VM-Exit. In addition to all GPRs, XSAVE-state is also required in Phase II.
	/// - 3: Reserved.
	#[bits(2)]
	pub request_full_context: usize,
}

impl VtStackContextFlags
{
	pub const REQUEST_VOLATILE_REGISTERS: u32 = 0;
	pub const REQUEST_ALL_GPR: u32 = 1;
	pub const REQUEST_FULL_CONTEXT: u32 = 2;
}

#[repr(C, align(16))]
pub struct VtStackTop
{
	pub arg_home: [u64; 4],
	pub gpr_state: GprState,
	pub guest_frame: InterruptStackFrameWithErrorCode,
	pub xsave_state: *mut c_void,
	pub vcpu: *mut VtVcpu,
	pub custom_vcpu: *mut c_void, // NOT IMPLEMENTED IN RUST
	pub nested_vcpu: *mut c_void, // NOT IMPLEMENTED IN RUST
	pub proc_id: u32,
	// This flag indicates whether the assembly code should use vmlaunch or vmresume.
	pub flags: VtStackContextFlags,
	pub guest_xcr0: u64,
	pub host_xcr0: u64,
	pub xsaves_mask: u64,
}

pub struct VtStackMemoryDescriptor
{
	descriptor: MemoryDescriptor<HYPERVISOR_STACK_PAGE_COUNT, c_void>,
	high_va: u64,
}

impl VtStackMemoryDescriptor
{
	const fn null() -> Self
	{
		Self { descriptor: MemoryDescriptor::null(), high_va: 0 }
	}

	fn init(&mut self, high_va: u64)
	{
		self.descriptor = MemoryDescriptor::alloc().expect("Failed to allocate hypervisor stack!");
		self.high_va = high_va;
	}
}

pub struct VtVcpu
{
	pub vmcs: MemoryDescriptor<1, c_void>,
	pub vmxon: MemoryDescriptor<1, c_void>,
	pub hv_stack: VtStackMemoryDescriptor,
	pub hypervisor: *mut c_void,
	pub ist: [VtStackMemoryDescriptor; 8],
	pub host_xsave: BoxedXState,
	pub cpuid_fms: u32,
	/// CPUID data presented to the guest. It is processor-specific (e.g.: APIC IDs), so it is built in `subvert_i`.
	pub static_cpuid: StaticCpuidData,
	pub vcpu_id: u32,
	pub under_hvm: bool,
	pub apic_id: u8,
	pub x2apic_id: u32,
	pub host_cpu: HostProcessor,
	pub mshv_ctxt: MshvVcpuContext,
	pub msr_auto_host: [VmxMsrAutoItem; 5],
	pub msr_auto_guest: [VmxMsrAutoItem; 5],
	pub cached_ctxt: CachedExitContext,
	/// Stack of acknowledged interrupts held pending for the guest, in the order of arrival. \
	/// Only interrupts that cannot be put back into the physical Local APIC (e.g.: ExtINT from 8259 PIC) are held here. \
	/// The 8259 PICs have 16 IRQs at most, and they arrive in the ascending order of priority.
	pub held_irqs: StaticVec<16, u8>,
	/// Set if "external-interrupt exiting" is temporarily cleared while waiting for the interrupt-window.
	pub extint_exiting_suspended: bool,
	/// An NMI is pending for the guest.
	pub nmi_pending: bool,
	/// Set by the host's NMI handler if an NMI is taken in VMX root operation.
	pub host_nmi: AtomicBool,
	// This context handles exceptions.
	pub gs_context: PerCpuGsState,
}

impl Default for VtVcpu
{
	fn default() -> Self
	{
		let std_leaf = StandardProcessorFeatureIdentifiers::cpuid();
		Self {
			vmcs: MemoryDescriptor::null(),
			vmxon: MemoryDescriptor::null(),
			hv_stack: VtStackMemoryDescriptor::null(),
			hypervisor: null_mut(),
			ist: [const { VtStackMemoryDescriptor::null() }; 8],
			host_xsave: BoxedXState::null(),
			cpuid_fms: (std_leaf.ext_model() << 16) | 0x600,
			static_cpuid: StaticCpuidData::default(),
			vcpu_id: 0,
			under_hvm: false,
			apic_id: 0,
			x2apic_id: 0,
			host_cpu: HostProcessor::default(),
			mshv_ctxt: MshvVcpuContext::new(&VT_MSHV_VCPU_OPS),
			msr_auto_host: [VmxMsrAutoItem::default(); 5],
			msr_auto_guest: [VmxMsrAutoItem::default(); 5],
			cached_ctxt: CachedExitContext::default(),
			held_irqs: StaticVec::new(),
			extint_exiting_suspended: false,
			nmi_pending: false,
			host_nmi: AtomicBool::new(false),
			gs_context: PerCpuGsState::default(),
		}
	}
}

unsafe extern "C" {
	#[allow(improper_ctypes)]
	fn nvc_vt_subvert_processor_a(stack: *mut VtVcpu);
	fn nvc_vt_exit_handler_a();
	fn nvc_vt_guest_start();
}

global_asm!(include_str!("vt_hv.s"));

#[unsafe(no_mangle)]
unsafe extern "C" fn nvc_vt_subvert_processor_i(vcpu: *mut VtVcpu, gsp: usize, gssp: usize)
{
	unsafe { (*vcpu).subvert_i(gsp, gssp) }
}

static VT_MSHV_VCPU_OPS: MshvVcpuOps =
	MshvVcpuOps { inform_apic_icr: VtVcpu::inform_apic_icr, in_long_mode: VtVcpu::in_long_mode, get_vp_index: VtVcpu::get_vp_index };

impl VtVcpu
{
	unsafe fn inform_apic_icr(vcpu: *mut c_void, icr_lo: u32, icr_hi: u32)
	{
		let vcpu: &mut Self = unsafe { &mut *vcpu.cast() };
		// INIT and Startup-IPI must go through the filter.
		if !vcpu.filter_icr(icr_lo, icr_hi)
		{
			lapic_write_icr(icr_lo, icr_hi);
		}
	}

	fn in_long_mode(vcpu: *const c_void) -> bool
	{
		let vcpu: &Self = unsafe { &*vcpu.cast() };
		vcpu.get_current_bitness() == 64
	}

	fn get_vp_index(vcpu: *const c_void) -> u32
	{
		let vcpu: &Self = unsafe { &*vcpu.cast() };
		vcpu.vcpu_id
	}

	#[inline(always)]
	pub fn get_stack_top<'a>(&self) -> &'a VtStackTop
	{
		unsafe { &*self.hv_stack.descriptor.virt.byte_add(HYPERVISOR_STACK_SIZE - size_of::<VtStackTop>()).cast() }
	}

	#[inline(always)]
	pub fn get_stack_top_mut<'a>(&mut self) -> &'a mut VtStackTop
	{
		unsafe { &mut *self.hv_stack.descriptor.virt.byte_add(HYPERVISOR_STACK_SIZE - size_of::<VtStackTop>()).cast() }
	}

	/// ## `can_inject_extint` method
	/// Check if an external interrupt can be injected into the guest upon next VM-Entry.
	///
	/// TPR is not checked here: NoirVisor does not shadow the TPR, so the guest's TPR is the physical TPR. \
	/// The physical Local APIC would not dispense an interrupt masked by TPR in the first place.
	fn can_inject_extint(&mut self) -> bool
	{
		// Only one event can be injected per VM-Entry.
		if VmxEntryInterruptionInformation::from_bits(vmread32(VMENTRY_INTERRUPTION_INFORMATION_FIELD).unwrap()).valid()
		{
			return false;
		}
		// External interrupts are masked by RFLAGS.IF.
		if !self.cached_ctxt.rflags().r#if()
		{
			return false;
		}
		// External interrupts are masked by interrupt-shadow.
		let interruptibility = self.cached_ctxt.interruptibility();
		if interruptibility.blocking_by_sti() || interruptibility.blocking_by_mov_ss()
		{
			return false;
		}
		// External interrupts can only be injected in active state or HLT state.
		matches!(vmread32(GUEST_ACTIVITY_STATE).unwrap(), ActivityState::ACTIVE | ActivityState::HLT)
	}

	fn setup_msr_auto_list(&mut self, state: &ProcessorState)
	{
		self.msr_auto_guest[0] = VmxMsrAutoItem::new(MSR_STAR, state.star);
		self.msr_auto_guest[1] = VmxMsrAutoItem::new(MSR_LSTAR, state.lstar);
		self.msr_auto_guest[2] = VmxMsrAutoItem::new(MSR_CSTAR, state.cstar);
		self.msr_auto_guest[3] = VmxMsrAutoItem::new(MSR_SFMASK, state.sfmask);
		self.msr_auto_guest[4] = VmxMsrAutoItem::new(MSR_KERNEL_GS_BASE, state.gsswap);
		self.msr_auto_host[0] = VmxMsrAutoItem::new(MSR_STAR, state.star);
		self.msr_auto_host[1] = VmxMsrAutoItem::new(MSR_LSTAR, state.lstar);
		self.msr_auto_host[2] = VmxMsrAutoItem::new(MSR_CSTAR, state.cstar);
		self.msr_auto_host[3] = VmxMsrAutoItem::new(MSR_SFMASK, state.sfmask);
		self.msr_auto_host[4] = VmxMsrAutoItem::new(MSR_KERNEL_GS_BASE, state.gsswap);
		unsafe {
			vmwrite32(VMENTRY_MSR_LOAD_COUNT, self.msr_auto_guest.len() as u32);
			vmwrite64(VMENTRY_MSR_LOAD_ADDRESS, noir_get_physical_address(self.msr_auto_guest.as_mut_ptr().cast()));
			vmwrite32(VMEXIT_MSR_STORE_COUNT, self.msr_auto_guest.len() as u32);
			vmwrite64(VMEXIT_MSR_STORE_ADDRESS, noir_get_physical_address(self.msr_auto_guest.as_mut_ptr().cast()));
			vmwrite32(VMEXIT_MSR_LOAD_COUNT, self.msr_auto_host.len() as u32);
			vmwrite64(VMEXIT_MSR_LOAD_ADDRESS, noir_get_physical_address(self.msr_auto_host.as_mut_ptr().cast()));
		}
	}

	fn setup_host_state_area(&mut self, state: &ProcessorState)
	{
		let hv: *const VtHypervisor = self.hypervisor.cast();
		let (gdt_base, idt_base) = unsafe {
			let stack: *mut VtStackTop =
				self.hv_stack.descriptor.virt.byte_add(HYPERVISOR_STACK_SIZE - size_of::<VtStackTop>()).cast();
			// Setup Host State.
			let mut ist: [*mut c_void; 8] = [null_mut(); 8];
			ist[1] = (self.ist[1].high_va + HYPERVISOR_STACK_SIZE as u64) as *mut c_void;
			HostProcessor::build(&mut self.host_cpu, &ist);
			let idtr = (*hv).host.idt.get_reg();
			let gdtr = self.host_cpu.gdt.get_reg();
			// Setup Host Stack
			(*stack).vcpu = self as *mut Self;
			(*stack).custom_vcpu = null_mut();
			(*stack).nested_vcpu = null_mut();
			(*stack).proc_id = self.vcpu_id;
			(*stack).flags = VtStackContextFlags::from_bits(0);
			// Also load into host now.
			write_idtr(&raw const idtr);
			write_gdtr(&raw const gdtr);
			write_tr(self.host_cpu.tr_sel);
			write_cr3((*hv).host.paging.cr3.phys);
			// Test IDT.
			// xpf_core::asm::misc::ud2();
			(gdtr.base, idtr.base)
		};
		// Load them into VMCS.
		vmwriteptr(HOST_GDTR_BASE, gdt_base as usize);
		vmwriteptr(HOST_IDTR_BASE, idt_base as usize);
		vmwrite16(HOST_TR_SELECTOR, self.host_cpu.tr_sel);
		vmwriteptr(HOST_TR_BASE, &raw const self.host_cpu.tss as usize);
		// Host State Area - Segment Selectors
		vmwrite16(HOST_CS_SELECTOR, state.cs.selector & SELECTOR_RPLTI_MASK);
		vmwrite16(HOST_DS_SELECTOR, state.ds.selector & SELECTOR_RPLTI_MASK);
		vmwrite16(HOST_ES_SELECTOR, state.es.selector & SELECTOR_RPLTI_MASK);
		vmwrite16(HOST_FS_SELECTOR, state.fs.selector & SELECTOR_RPLTI_MASK);
		vmwrite16(HOST_GS_SELECTOR, state.gs.selector & SELECTOR_RPLTI_MASK);
		vmwrite16(HOST_SS_SELECTOR, state.ss.selector & SELECTOR_RPLTI_MASK);
		// Host State Area - Segment Bases
		vmwriteptr(HOST_FS_BASE, state.fs.base as usize);
		vmwriteptr(HOST_GS_BASE, &raw mut self.gs_context as usize);
		self.gs_context.this = &raw mut self.gs_context;
		self.gs_context.host_vcpu = (&raw mut *self).cast();
		self.gs_context.stack_base = self.hv_stack.high_va;
		// Host State Area - Control Registers
		vmwriteptr(HOST_CR0, state.cr0);
		vmwriteptr(HOST_CR3, unsafe { (*hv).host.paging.cr3.phys } as usize);
		vmwriteptr(HOST_CR4, state.cr4);
		vmwrite64(HOST_MSR_IA32_EFER, state.efer);
		// Host State Area - Stack Pointer, Instruction Pointer
		vmwriteptr(HOST_RSP, self.hv_stack.high_va as usize + HYPERVISOR_STACK_SIZE - size_of::<VtStackTop>());
		vmwriteptr(HOST_RIP, nvc_vt_exit_handler_a as *const c_void as usize);
	}

	fn setup_guest_state_area(&self, state: &ProcessorState, gsp: usize, gssp: usize)
	{
		// Guest State Area - CS Segment
		vmwrite16(GUEST_CS_SELECTOR, state.cs.selector);
		vmwrite32(GUEST_CS_LIMIT, state.cs.limit);
		vmwrite32(GUEST_CS_ACCESS_RIGHTS, SegmentAccessRights::from_raw(state.cs.selector, state.cs.attrib).into_bits());
		vmwriteptr(GUEST_CS_BASE, state.cs.base as usize);
		// Guest State Area - DS Segment
		vmwrite16(GUEST_DS_SELECTOR, state.ds.selector);
		vmwrite32(GUEST_DS_LIMIT, state.ds.limit);
		vmwrite32(GUEST_DS_ACCESS_RIGHTS, SegmentAccessRights::from_raw(state.ds.selector, state.ds.attrib).into_bits());
		vmwriteptr(GUEST_DS_BASE, state.ds.base as usize);
		// Guest State Area - ES Segment
		vmwrite16(GUEST_ES_SELECTOR, state.es.selector);
		vmwrite32(GUEST_ES_LIMIT, state.es.limit);
		vmwrite32(GUEST_ES_ACCESS_RIGHTS, SegmentAccessRights::from_raw(state.es.selector, state.es.attrib).into_bits());
		vmwriteptr(GUEST_ES_BASE, state.es.base as usize);
		// Guest State Area - FS Segment
		vmwrite16(GUEST_FS_SELECTOR, state.fs.selector);
		vmwrite32(GUEST_FS_LIMIT, state.fs.limit);
		vmwrite32(GUEST_FS_ACCESS_RIGHTS, SegmentAccessRights::from_raw(state.fs.selector, state.fs.attrib).into_bits());
		vmwriteptr(GUEST_FS_BASE, state.fs.base as usize);
		// Guest State Area - GS Segment
		vmwrite16(GUEST_GS_SELECTOR, state.gs.selector);
		vmwrite32(GUEST_GS_LIMIT, state.gs.limit);
		vmwrite32(GUEST_GS_ACCESS_RIGHTS, SegmentAccessRights::from_raw(state.gs.selector, state.gs.attrib).into_bits());
		vmwriteptr(GUEST_GS_BASE, state.gs.base as usize);
		// Guest State Area - SS Segment
		vmwrite16(GUEST_SS_SELECTOR, state.ss.selector);
		vmwrite32(GUEST_SS_LIMIT, state.ss.limit);
		vmwrite32(GUEST_SS_ACCESS_RIGHTS, SegmentAccessRights::from_raw(state.ss.selector, state.ss.attrib).into_bits());
		vmwriteptr(GUEST_SS_BASE, state.ss.base as usize);
		// Guest State Area - TR Segment
		vmwrite16(GUEST_TR_SELECTOR, state.tr.selector);
		vmwrite32(GUEST_TR_LIMIT, state.tr.limit);
		vmwrite32(
			GUEST_TR_ACCESS_RIGHTS,
			SegmentAccessRights::new().with_present(true).with_segment_type(SegmentFlags::BUSY_TSS as u32).into_bits(),
		);
		vmwriteptr(GUEST_TR_BASE, state.tr.base as usize);
		// Guest State Area - LDTR Segment
		vmwrite16(GUEST_LDTR_SELECTOR, state.ldtr.selector);
		vmwrite32(GUEST_LDTR_LIMIT, state.ldtr.limit);
		vmwrite32(GUEST_LDTR_ACCESS_RIGHTS, SegmentAccessRights::from_raw(state.ldtr.selector, state.ldtr.attrib).into_bits());
		vmwriteptr(GUEST_LDTR_BASE, state.ldtr.base as usize);
		// Guest State Area - IDTR and GDTR
		vmwrite32(GUEST_GDTR_LIMIT, state.gdtr.limit);
		vmwriteptr(GUEST_GDTR_BASE, state.gdtr.base as usize);
		vmwrite32(GUEST_IDTR_LIMIT, state.idtr.limit);
		vmwriteptr(GUEST_IDTR_BASE, state.idtr.base as usize);
		// Save Control Registers.
		vmwriteptr(GUEST_CR0, state.cr0);
		vmwriteptr(GUEST_CR3, state.cr3);
		vmwriteptr(GUEST_CR4, state.cr4);
		// vmwriteptr(CR0_READ_SHADOW,state.cr0);
		vmwriteptr(CR4_READ_SHADOW, Cr4::from_bits(state.cr4 as u64).with_vmxe(false).into_bits() as usize);
		// CR8 is not touched: TPR is not shadowed, so guest and host share the physical TPR.
		// The guest's TPR must be retained in the physical Local APIC so that it masks interrupts for the guest.
		// Save Debug Registers.
		vmwriteptr(GUEST_DR7, state.dr7);
		// Save Model-Specific Registers.
		vmwrite64(GUEST_MSR_IA32_DEBUG_CTRL, state.debug_ctrl);
		vmwrite32(GUEST_MSR_IA32_SYSENTER_CS, state.sysenter_cs as u32);
		vmwrite64(GUEST_MSR_IA32_SYSENTER_ESP, state.sysenter_esp);
		vmwrite64(GUEST_MSR_IA32_SYSENTER_EIP, state.sysenter_eip);
		vmwrite64(GUEST_MSR_IA32_EFER, state.efer);
		vmwrite64(GUEST_MSR_IA32_PAT, state.pat);
		// Save rflags, rsp and rip.
		vmwriteptr(GUEST_SSP, gssp);
		vmwriteptr(GUEST_RSP, gsp);
		vmwriteptr(GUEST_RIP, nvc_vt_guest_start as *const c_void as usize);
		vmwriteptr(GUEST_RFLAGS, 2);
		// VMCS Link Pointer.
		vmwrite64(VMCS_LINK_POINTER, u64::MAX);
	}

	fn setup_pinbased_controls(&self, true_msr: bool)
	{
		let mut pin_ctrl = VmxPinBasedControls::from_bits(0);
		// Setup Pin-Based VM-Execution Controls.
		// Filter unsupported fields.
		let pin_ctrl_msr = VmxPinBasedCtrlMsr::read(true_msr);
		// External-interrupt exiting allows NoirVisor to filter out interrupts owned by the hypervisor
		// (e.g.: IOMMU fault events). Other interrupts are reflected back to the guest.
		pin_ctrl.set_external_interrupt_exiting(true);
		// NMIs are intercepted so that NoirVisor can kick processors with NMIs in order to emulate INIT signals.
		// Virtual NMIs let the processor track the NMI-blocking of the guest.
		pin_ctrl.set_nmi_exiting(true);
		pin_ctrl.set_virtual_nmi(true);
		pin_ctrl |= pin_ctrl_msr.get_allowed0();
		pin_ctrl &= pin_ctrl_msr.get_allowed1();
		// Write to VMCS.
		vmwrite32(PIN_BASED_VM_EXECUTION_CONTROLS, pin_ctrl.into_bits());
	}

	fn setup_procbased_controls(&mut self, true_msr: bool)
	{
		// Setup Primary Processor-Based VM-Execution Controls
		let mut proc_ctrl = VmxPrimaryProcessorControls::from_bits(0);
		// Do not use TPR-shadow! NoirVisor does not virtualize the Local APIC.
		// The physical Local APIC dispenses interrupts according to its own TPR,
		// so the guest's TPR must remain in the physical Local APIC.
		proc_ctrl.set_use_io_bitmap(true);
		proc_ctrl.set_use_msr_bitmap(true);
		proc_ctrl.set_activate_secondary_controls(true);
		// Filter unsupported fields.
		let proc_ctrl_msr = VmxPriProcCtrlMsr::read(true_msr);
		proc_ctrl |= proc_ctrl_msr.get_allowed0();
		proc_ctrl &= proc_ctrl_msr.get_allowed1();
		self.cached_ctxt.write_proc_ctrl1(proc_ctrl);
		// Setup Secondary Processor-Based VM-Execution Controls
		let mut proc_ctrl2 = VmxSecondaryProcessorControls::from_bits(0);
		proc_ctrl2.set_enable_ept(true);
		proc_ctrl2.set_enable_rdtscp(true);
		proc_ctrl2.set_enable_vpid(true);
		proc_ctrl2.set_unrestricted_guest(true);
		proc_ctrl2.set_enable_invpcid(true);
		proc_ctrl2.set_enable_xsaves_xrstors(true);
		proc_ctrl2.set_enable_umwait(true);
		// Filter unsupported fields.
		let proc_ctrl2_msr = VmxSecProcCtrlMsr::read();
		proc_ctrl2 |= proc_ctrl2_msr.get_allowed0();
		proc_ctrl2 &= proc_ctrl2_msr.get_allowed1();
		// Write to VMCS.
		vmwrite32(PRIMARY_PROCESSOR_BASED_VM_EXECUTION_CONTROLS, proc_ctrl.into_bits());
		vmwrite32(SECONDARY_PROCESSOR_BASED_VM_EXECUTION_CONTROLS, proc_ctrl2.into_bits());
	}

	fn setup_vmexit_controls(&self, true_msr: bool)
	{
		// Setup VM-Exit Controls
		let mut exit_ctrl = VmxExitControls::from_bits(0);
		exit_ctrl.set_save_debug_controls(true);
		// Acknowledging interrupts on exit lets us know the vector of the external interrupt.
		exit_ctrl.set_acknowledge_interrupt_on_exit(true);
		exit_ctrl.set_host_address_space_size(cfg!(target_arch = "x86_64"));
		exit_ctrl.set_load_efer(true);
		exit_ctrl.set_save_efer(true);
		exit_ctrl.set_load_pat(true);
		exit_ctrl.set_save_pat(true);
		// Filter unsupported fields.
		let exit_ctrl_msr = VmxExitCtrlMsr::read(true_msr);
		exit_ctrl |= exit_ctrl_msr.get_allowed0();
		exit_ctrl &= exit_ctrl_msr.get_allowed1();
		// Write to VMCS.
		vmwrite32(VMEXIT_CONTROLS, exit_ctrl.into_bits());
	}

	fn setup_vmentry_controls(&self, true_msr: bool)
	{
		// Setup VM-Entry Controls
		let mut entry_ctrl = VmxEntryControls::from_bits(0);
		entry_ctrl.set_load_debug_controls(true);
		entry_ctrl.set_ia32e_mode_guest(cfg!(target_arch = "x86_64"));
		entry_ctrl.set_load_efer(true);
		entry_ctrl.set_load_pat(true);
		// Filter unsupported fields.
		let entry_ctrl_msr = VmxEntryCtrlMsr::read(true_msr);
		entry_ctrl |= entry_ctrl_msr.get_allowed0();
		entry_ctrl &= entry_ctrl_msr.get_allowed1();
		vmwrite32(VMENTRY_CONTROLS, entry_ctrl.into_bits());
	}

	fn setup_memory_virtualization(&self)
	{
		let mut eptp = VmxEptPointer::from(0);
		eptp.set_page_walk_length(3);
		eptp.set_ept_memory_type(MEMORY_TYPE_WB as u64);
		// Disable a/d flags because not all CPUs necessarily support it.
		eptp.set_enable_ad_flags(false);
		unsafe {
			let hv: *const VtHypervisor = self.hypervisor.cast();
			eptp.set_eptp_pa((*hv).eptm.pml4e.phys >> PAGE_4KB_SHIFT);
		}
		vmwrite16(GUEST_VPID, 1);
		vmwrite64(EPT_POINTER, eptp.into_bits());
	}

	fn setup_control_area(&mut self)
	{
		let true_msr = VmxBasicMsr::read().use_true_msr();
		self.setup_pinbased_controls(true_msr);
		self.setup_procbased_controls(true_msr);
		self.setup_vmexit_controls(true_msr);
		self.setup_vmentry_controls(true_msr);
		self.setup_memory_virtualization();
		unsafe {
			let hv: *const VtHypervisor = self.hypervisor.cast();
			// vmwriteptr(CR0_GUEST_HOST_MASK,CR0_PG as usize);
			vmwriteptr(CR4_GUEST_HOST_MASK, Cr4::new().with_vmxe(true).into_bits() as usize);
			vmwrite64(ADDRESS_OF_MSR_BITMAP, (*hv).msr_bitmap.phys);
			vmwrite64(ADDRESS_OF_IO_BITMAP_A, (*hv).io_bitmap_a.phys);
			vmwrite64(ADDRESS_OF_IO_BITMAP_B, (*hv).io_bitmap_b.phys);
		}
	}

	fn subvert_i(&mut self, gsp: usize, gssp: usize)
	{
		let state = ProcessorState::new();
		self.mshv_ctxt.root = (&raw mut *self).cast();
		// Setup APIC ID.
		let cpu_feat_id = StandardProcessorFeatureIdentifiers::cpuid();
		let ext_topo_enum: ExtendedTopologyEnumeration<0> = ExtendedTopologyEnumeration::cpuid();
		self.apic_id = cpu_feat_id.local_apic_id();
		self.x2apic_id = ext_topo_enum.d.x2apic_id();
		// Processors without the Extended Topology Enumeration leaf don't support x2APIC.
		if self.x2apic_id == 0
		{
			self.x2apic_id = self.apic_id as u32;
		}
		// The vCPU was built on the BSP. Build CPUID data on this processor so that it has this processor's APIC IDs and topology.
		self.static_cpuid = StaticCpuidData::new();
		self.setup_guest_state_area(&state, gsp, gssp);
		self.setup_msr_auto_list(&state);
		self.setup_host_state_area(&state);
		self.setup_control_area();
		self.cached_ctxt.flush();
		{
			let cpu_feat_id = StandardProcessorFeatureIdentifiers::cpuid();
			let stack = self.get_stack_top_mut();
			stack.xsave_state = self.host_xsave.as_mut_ptr().cast();
			// Set to the maximum XCR0.
			// Current implementation would only support up to AVX, AVX512 excluded.
			stack.host_xcr0 = 1;
			stack.host_xcr0 |= (cpu_feat_id.sse() as u64) << 1;
			stack.host_xcr0 |= (cpu_feat_id.avx() as u64) << 2;
			stack.guest_xcr0 = unsafe { _xgetbv(0) };
			stack.xsave_state = self.host_xsave.as_mut_ptr().cast();
			stack.xsaves_mask = 7;
			trace!("Using Guest XCR0 as 0x{:X}, Host XCR0 as 0x{:X}...", stack.guest_xcr0, stack.host_xcr0);
		}
		let cr4 = vmreadptr(HOST_CR4).unwrap();
		info!("Using Host CR4=0x{cr4:X}");
		info!("Processor {} completed setting up VMCS!", self.vcpu_id);
		// NMIs taken by the host are virtualized from now on.
		self.gs_context.nmi_handler = Some(VtVcpu::accept_nmi);
		// INIT and Startup-IPI aimed at this processor will be emulated from now on.
		let hv: &VtHypervisor = unsafe { &*self.hypervisor.cast() };
		hv.ipi_mailboxes[self.vcpu_id as usize].go_online(self.apic_id, self.x2apic_id);
		// xpf_core::asm::misc::int3();
		let r = unsafe { vmlaunch() };
		panic!("Failed to launch VM! {r}");
	}

	fn subvert(&mut self)
	{
		info!("Processor {} entered subversion routine!", self.vcpu_id);
		let vt_basic = VmxBasicMsr::read();
		// Setup Revision Identifier.
		unsafe {
			self.vmxon.virt.cast::<u32>().write(vt_basic.revision_id());
			self.vmcs.virt.cast::<u32>().write(vt_basic.revision_id());
		}
		// Enable VMX in CR0 and CR4.
		let mut cr0 = read_cr0();
		cr0 |= rdmsr(MSR_VMX_CR0_FIXED0);
		cr0 &= rdmsr(MSR_VMX_CR0_FIXED1);
		write_cr0(cr0);
		// In addition to CR4.VMXE, we also add following bits.
		// CR4.OSXSAVE bit is required to execute xsetbv instruction.
		let mut cr4 = Cr4::from_bits(read_cr4());
		cr4.set_osfxsr(true);
		cr4.set_osxmmexcpt(true);
		cr4.set_osxsave(true);
		cr4 |= rdmsr(MSR_VMX_CR4_FIXED0);
		cr4 &= rdmsr(MSR_VMX_CR4_FIXED1);
		write_cr4(cr4.into_bits());
		match unsafe { vmxon(&raw const self.vmxon.phys) }
		{
			VmxResult::Ok(_) => match unsafe { vmclear(&raw const self.vmcs.phys) }
			{
				VmxResult::Ok(_) => match unsafe { vmptrld(&raw const self.vmcs.phys) }
				{
					VmxResult::Ok(_) =>
					{
						info!("VMCS has been loaded to CPU {} successfully!", self.vcpu_id);
						unsafe {
							nvc_vt_subvert_processor_a(self as *mut Self);
						}
						// Don't print to the system's debugger here: this routine runs on Application Processors as well.
						// In UEFI, the system's debugger is the Console Output Protocol of the Boot Services, which
						// is not multiprocessor-safe. Calling it from an AP races with the BSP on the TPL and may trap the
						// AP into a dead loop due to a failed assertion in the firmware.
						info!("Processor {} completed subversion!", self.vcpu_id);
					}
					r => panic!("Failed to execute vmptrld! Reason: {r}"),
				},
				r => panic!("Failed to execute vmclear! Reason: {r}"),
			},
			r => panic!("Failed to execute VMXON! Reason: {r}"),
		}
	}
}

pub struct VtHypervisor
{
	pub vcpus: Vec<VtVcpu>,
	pub msr_bitmap: MemoryDescriptor<1, usize>,
	pub io_bitmap_a: MemoryDescriptor<1, usize>,
	pub io_bitmap_b: MemoryDescriptor<1, usize>,
	pub eptm: VtEptManager,
	pub host: HostSystem,
	pub iommu_manager: Option<Box<dyn IommuOps>>,
	pub pio_space: IoAddressSpace,
	pub mmio_space: IoAddressSpace,
	/// INIT and Startup-IPI posted to each processor.
	pub ipi_mailboxes: Vec<IpiMailbox>,
	pub image_base: *mut c_void,
	pub image_size: u32,
	pub xsave_size: usize,
	pub features: EnabledFeatures,
	pub rmt_root: ReverseMappingTableRoot,
	/// Interrupt handlers of the hypervisor. Interrupts owned by them will not be reflected to the guest.
	pub int_space: InterruptSpace,
	/// IOMMU fault events are unmasked upon the first intercepted external interrupt after subversion. \
	/// Only the host context of a subverted processor can access the IOMMU, and interrupts are blocked there, \
	/// so the first fault event is guaranteed to be intercepted.
	pub iommu_fault_events_armed: AtomicBool,
}

impl VtHypervisor
{
	/// ## `enable_iommu_fault_events` method
	/// Unmask IOMMU fault events if they are armed. Fault events are delivered to the current processor. \
	/// Call this method in the host context.
	pub fn enable_iommu_fault_events(&self)
	{
		// Check before swapping, so that processors don't contend for the cache line on every interrupt.
		if self.iommu_fault_events_armed.load(Ordering::Relaxed)
			&& self.iommu_fault_events_armed.swap(false, Ordering::Relaxed)
			&& let Some(iommu) = &self.iommu_manager
		{
			iommu.enable_fault_events();
		}
	}

	pub fn is_rip_from_hypervisor(&self, rip: usize) -> bool
	{
		let start = self.image_base as usize;
		let end = start + self.image_size as usize;
		(start..end).contains(&rip)
	}
}

impl Default for VtHypervisor
{
	fn default() -> Self
	{
		let xsave_cpuid = ExtendedStateEnumeration0::cpuid();
		Self {
			vcpus: Vec::with_capacity(unsafe { noir_get_processor_count() as usize }),
			msr_bitmap: MemoryDescriptor::null(),
			io_bitmap_a: MemoryDescriptor::null(),
			io_bitmap_b: MemoryDescriptor::null(),
			eptm: VtEptManager::default(),
			host: HostSystem::build(),
			iommu_manager: None,
			pio_space: IoAddressSpace { regions: Vec::new() },
			mmio_space: IoAddressSpace { regions: Vec::new() },
			ipi_mailboxes: Vec::new(),
			image_base: null_mut(),
			image_size: 0,
			xsave_size: xsave_cpuid.supported_size() as usize,
			features: EnabledFeatures::get(),
			rmt_root: ReverseMappingTableRoot::new(),
			int_space: InterruptSpace::new(),
			iommu_fault_events_armed: AtomicBool::new(false),
		}
	}
}

impl HypervisorCapabilities for VtHypervisor
{
	fn check_support() -> u32
	{
		let cpu_feat_id = StandardProcessorFeatureIdentifiers::cpuid();
		let mut supportability: u32 = 0;
		if cpu_feat_id.vmx()
		{
			let mut basic_requirement: bool = true;
			let vt_basic = VmxBasicMsr::read();
			let use_true_msr = vt_basic.use_true_msr();
			let pin_sup = VmxPinBasedCtrlMsr::read(use_true_msr);
			let pri_proc_sup = VmxPriProcCtrlMsr::read(use_true_msr);
			let exit_sup = VmxExitCtrlMsr::read(use_true_msr);
			let entry_sup = VmxEntryCtrlMsr::read(use_true_msr);
			// Most of the following requirements are necessary for NoirVisor CVM feature.
			// External-Interrupt Exiting and Interrupt-Acknowledging on Exit are required
			// for filtering IOMMU-fault interrupts.
			basic_requirement &= pin_sup.get_allowed1().external_interrupt_exiting();
			basic_requirement &= pin_sup.get_allowed1().nmi_exiting();
			basic_requirement &= pin_sup.get_allowed1().virtual_nmi();
			basic_requirement &= pri_proc_sup.get_allowed1().interrupt_window_exiting();
			basic_requirement &= pri_proc_sup.get_allowed1().use_tsc_offsetting();
			basic_requirement &= pri_proc_sup.get_allowed1().hlt_exiting();
			basic_requirement &= pri_proc_sup.get_allowed1().nmi_window_exiting();
			basic_requirement &= pri_proc_sup.get_allowed1().unconditional_io_exiting();
			// Note that Microsoft Hyper-V does not expose MTF its guest.
			// It also implies if you're testing NoirVisor with KVM in WSL2, this requirement can't be satisfied.
			// basic_requirement&=pri_proc_sup.get_allowed1().monitor_trap_flag();
			basic_requirement &= pri_proc_sup.get_allowed1().use_msr_bitmap();
			basic_requirement &= exit_sup.get_allowed1().acknowledge_interrupt_on_exit();
			basic_requirement &= exit_sup.get_allowed1().load_efer();
			basic_requirement &= exit_sup.get_allowed1().save_efer();
			basic_requirement &= exit_sup.get_allowed1().load_pat();
			basic_requirement &= exit_sup.get_allowed1().save_pat();
			basic_requirement &= entry_sup.get_allowed1().load_efer();
			basic_requirement &= entry_sup.get_allowed1().load_pat();
			// While NoirVisor doesn't really support being a 32-bit hypervisor,
			// let's still put it in conditional-compilation block
			#[cfg(target_arch = "x86_64")]
			{
				basic_requirement &= exit_sup.get_allowed1().host_address_space_size();
				basic_requirement &= entry_sup.get_allowed1().ia32e_mode_guest();
			}
			let vt_misc = VmxMiscMsr::read();
			if pri_proc_sup.get_allowed1().activate_secondary_controls()
			{
				let sec_proc_sup = VmxSecProcCtrlMsr::read();
				if sec_proc_sup.get_allowed1().enable_ept()
				{
					let ept_sup = VmxEptVpidCapMsr::read();
					let mut ept_requirement: bool = true;
					// We have a series of EPT feature requirements.
					ept_requirement &= ept_sup.support_wb_ept();
					// 2MiB-paging is NoirVisor's minimum requirement.
					// 1GiB-paging is preferred, but some processors don't support it (e.g.: vCPU in VMware).
					ept_requirement &= ept_sup.support_2mb_paging();
					ept_requirement &= ept_sup.support_invept();
					ept_requirement &= ept_sup.support_single_context_invept();
					ept_requirement &= ept_sup.support_global_context_invept();
					ept_requirement &= ept_sup.support_invvpid();
					ept_requirement &= ept_sup.support_ia_invvpid();
					ept_requirement &= ept_sup.support_sc_invvpid();
					ept_requirement &= ept_sup.support_ac_invvpid();
					if ept_requirement
					{
						supportability |= 2;
					}
				}
				basic_requirement &= sec_proc_sup.get_allowed1().enable_vpid();
				basic_requirement &= sec_proc_sup.get_allowed1().unrestricted_guest();
				let mut accel_nvirt_requirement: bool = true;
				accel_nvirt_requirement &= sec_proc_sup.get_allowed1().vmcs_shadowing();
				accel_nvirt_requirement &= vt_misc.allow_vmcs_write_anywhere();
				if accel_nvirt_requirement
				{
					supportability |= 4;
				}
			}
			basic_requirement &= vt_misc.support_wait_for_sipi_state();
			if basic_requirement
			{
				supportability |= 1;
			}
		}
		supportability
	}

	fn check_enabled() -> bool
	{
		let mut feat_ctrl = Ia32FeatureControl::read();
		sysdprintln!("IA32_FEATURE_CONTROL= 0x{:X}", feat_ctrl.into_bits());
		if !feat_ctrl.lock()
		{
			// In Bochs, VMX is disabled by default, but it's not locked.
			sysdprintln!("Enabling VMX since it's not locked...");
			feat_ctrl.set_vmx_out_smx(true);
			feat_ctrl.set_lock(true);
			wrmsr(MSR_FEATURE_CONTROL, feat_ctrl.into_bits());
			feat_ctrl = Ia32FeatureControl::read();
		}
		feat_ctrl.vmx_out_smx()
	}
}

unsafe impl Send for VtHypervisor {}
unsafe impl Sync for VtHypervisor {}

impl CvmHvOps for VtHypervisor
{
	fn create_vm(&self) -> Result<CvmHandle, Status>
	{
		Err(Status::NOT_IMPLEMENTED)
	}

	fn delete_vm(&self, _vm: CvmHandle) -> Result<(), Status>
	{
		Err(Status::NOT_IMPLEMENTED)
	}

	fn create_vcpu(&self, _vm: CvmHandle, _vcpu_id: u32, _vpcb_hpa: u64) -> Result<(), Status>
	{
		Err(Status::NOT_IMPLEMENTED)
	}

	fn delete_vcpu(&self, _vm: CvmHandle, _vcpu_id: u32) -> Result<(), Status>
	{
		Err(Status::NOT_IMPLEMENTED)
	}

	fn set_mapping(&self, _vm: CvmHandle, _info: &nvcvm::interface::CvmMapping, _hpa_list: &[u64]) -> Result<(), Status>
	{
		Err(Status::NOT_IMPLEMENTED)
	}

	fn iopm(&self) -> u64
	{
		0
	}

	fn msrpm(&self) -> u64
	{
		0
	}
}

impl HypervisorEssentials for VtHypervisor
{
	fn subvert_system(&mut self) -> Status
	{
		// Use a macro to help cleanup-on-fail and return.
		macro_rules! fail_cleanup
		{
			($($arg:tt)*) =>
			{
				{
					error!("{}",format_args!($($arg)*));
					return Status::INSUFFICIENT_RESOURCES;
				}
			};
		}
		info!("Subverting the system with Intel VT-x...");
		// Allocate various stuff. Note that they are required to be raw-pointer.
		match MemoryDescriptor::alloc()
		{
			Some(md) =>
			{
				self.msr_bitmap = md;
				let set_interception = |index: u32, read: bool, write: bool| {
					// Get bitmap position.
					let i = if (0..0x2000).contains(&index)
					{
						index
					}
					else if (0xC0000000..0xC0002000).contains(&index)
					{
						index - 0xC0000000
					}
					else
					{
						warn!("MSR (0x{index:X}) can't be intercepted via bitmap!");
						return;
					} as usize;
					let bmp_r: &mut RefBitmap<8192> = unsafe {
						RefBitmap::from_raw_mut_ptr(self.msr_bitmap.virt.byte_add(if index >= 0xC0000000 { 0x400 } else { 0 }).cast())
					};
					let bmp_w: &mut RefBitmap<8192> = unsafe {
						RefBitmap::from_raw_mut_ptr(
							self.msr_bitmap.virt.byte_add(if index >= 0xC0000000 { 0xC00 } else { 0x800 }).cast(),
						)
					};
					let _ = bmp_r.assign(i, read);
					let _ = bmp_w.assign(i, write);
				};
				// Intercept accesses to the microcode updater.
				set_interception(MSR_BIOS_UPDATE_TRIGGER, true, true);
				// Track the mode of the Local APIC.
				set_interception(MSR_APIC_BASE, false, true);
				// Filter INIT and Startup-IPI sent in x2APIC mode.
				set_interception(MSR_X2APIC_ICR, false, true);
				// Intercept accesses to VMX MSRs.
				set_interception(MSR_VMX_BASIC, true, false);
				set_interception(MSR_VMX_PIN_BASED_CTLS, true, false);
				set_interception(MSR_VMX_PROC_BASED_CTLS, true, false);
				set_interception(MSR_VMX_EXIT_CTLS, true, false);
				set_interception(MSR_VMX_ENTRY_CTLS, true, false);
				set_interception(MSR_VMX_MISC, true, false);
				set_interception(MSR_VMX_CR0_FIXED0, true, false);
				set_interception(MSR_VMX_CR0_FIXED1, true, false);
				set_interception(MSR_VMX_CR4_FIXED0, true, false);
				set_interception(MSR_VMX_CR4_FIXED1, true, false);
				set_interception(MSR_VMX_VMCS_ENUM, true, false);
				set_interception(MSR_VMX_PROC_BASED_CTLS2, true, false);
				set_interception(MSR_VMX_EPT_VPID_CAP, true, false);
				set_interception(MSR_VMX_TRUE_PIN_BASED_CTLS, true, false);
				set_interception(MSR_VMX_TRUE_PROC_BASED_CTLS, true, false);
				set_interception(MSR_VMX_TRUE_EXIT_CTLS, true, false);
				set_interception(MSR_VMX_TRUE_ENTRY_CTLS, true, false);
				set_interception(MSR_VMX_VMFUNC, true, false);
				set_interception(MSR_VMX_PROC_BASED_CTLS3, true, false);
				set_interception(MSR_VMX_EXIT_CTLS2, true, false);
			}
			None => fail_cleanup!("Failed to alloate MSR-Bitmap!"),
		}
		match MemoryDescriptor::alloc()
		{
			Some(md) => self.io_bitmap_a = md,
			None => fail_cleanup!("Failed to allocate I/O-Bitmap A!"),
		}
		match MemoryDescriptor::alloc()
		{
			Some(md) => self.io_bitmap_b = md,
			None => fail_cleanup!("Failed to allocate I/O-Bitmap B!"),
		}
		let vcpu_count = unsafe { noir_get_processor_count() };
		let mut stack_hi_va = (PAGE_2MB_SIZE as u64).wrapping_neg();
		let mut alloc_stack = || {
			stack_hi_va -= (HYPERVISOR_STACK_SIZE + PAGE_SIZE) as u64;
			stack_hi_va + PAGE_SIZE as u64
		};
		for i in 0..vcpu_count
		{
			let mut vcpu = VtVcpu::default();
			match MemoryDescriptor::alloc()
			{
				Some(md) => vcpu.vmxon = md,
				None => fail_cleanup!("Failed to allocate VMXON region for processor {i}!"),
			}
			match MemoryDescriptor::alloc()
			{
				Some(md) => vcpu.vmcs = md,
				None => fail_cleanup!("Failed to allocate VMCS for processor {i}!"),
			}
			vcpu.hv_stack.init(alloc_stack());
			self.host.paging.map_4kb_ranges(
				vcpu.hv_stack.high_va,
				vcpu.hv_stack.descriptor.phys,
				HYPERVISOR_STACK_PAGE_COUNT,
				true,
				true,
				true,
			);
			vcpu.ist[1].init(alloc_stack());
			self.host.paging.map_4kb_ranges(
				vcpu.ist[1].high_va,
				vcpu.ist[1].descriptor.phys,
				HYPERVISOR_STACK_PAGE_COUNT,
				true,
				true,
				true,
			);
			vcpu.hypervisor = self as *mut Self as *mut c_void;
			vcpu.host_xsave.init(self.xsave_size);
			vcpu.vcpu_id = i;
			self.vcpus.push(vcpu);
			self.ipi_mailboxes.push(IpiMailbox::new());
		}
		if self.features.enable_iommu()
		{
			// Initialize IOMMU.
			self.iommu_manager = create_iommu();
			if let Some(iommu) = &mut self.iommu_manager
			{
				iommu.setup_mapping();
				iommu.protect_ci();
				iommu.protect_allocated_pages();
				iommu.subvert();
				let mut v = iommu.get_bar_pages();
				// Add IOMMU BARs into the I/O Filter.
				while let Some(x) = v.pop()
				{
					self.mmio_space.add_region(x);
				}
				// Filter interrupts of the IOMMU (e.g.: fault events).
				let handlers = iommu.get_interrupt_handlers();
				let registered = !handlers.is_empty() && handlers.into_iter().all(|h| self.int_space.add_handler(h).is_ok());
				self.iommu_fault_events_armed.store(registered, Ordering::Relaxed);
			}
		}
		// External interrupts are filtered with the help of the physical Local APIC.
		let apic_base = ApicBar::from_bits(rdmsr(MSR_APIC_BASE));
		lapic_update_mode(apic_base.into_bits());
		// Filter writes to the xAPIC page so that INIT and Startup-IPI sent in xAPIC mode are intercepted.
		// Note: relocating the xAPIC page is not supported. Operating systems don't do this in practice.
		if apic_base.enable()
		{
			self.mmio_space.add_region(Box::new(LapicRegion::<VtVcpu>::new(apic_base.bar() << 12)));
		}
		// Initialize EPT.
		self.eptm.build_identity_map();
		self.eptm.setup_mmio_filter(&self.mmio_space);
		self.eptm.protect_ci();
		self.eptm.protect_allocated_pages();
		extern "C" fn subvert_processor_thunk(context: *mut c_void, processor_id: u32)
		{
			let hv: &mut VtHypervisor = unsafe { &mut *context.cast() };
			info!("Subverting processor {processor_id} with Intel VT-x...");
			match hv.vcpus.get_mut(processor_id as usize)
			{
				Some(vcpu) => vcpu.subvert(),
				None => panic!("Processor ID ({processor_id}) out of bounds! Check for broadcaster bugs!\n"),
			}
		}
		unsafe {
			nvc_store_image_info(&raw mut self.image_base, &raw mut self.image_size);
			debug!("Base: {:p}, Size: 0x{:X}", self.image_base, self.image_size);
			noir_generic_call(subvert_processor_thunk, self as *mut Self as *mut c_void);
		}
		info!("System subversion completed!");
		Status::SUCCESS
	}

	fn is_iommu_active(&self) -> bool
	{
		self.iommu_manager.is_some()
	}
}
