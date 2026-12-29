/*
 * NoirVisor Core in Rust
 *
 * Copyright (c) Zero Tang, 2018-2026. All rights reserved.
 *
 * This file is the customizable VM engine for Intel VT-x.
 *
 * This program is distributed in the hope that it will be useful, but
 * without any warranty (no matter implied warranty or merchantability
 * or fitness for a particular purpose, etc.).
 */

//! # Customizable VM engine for Intel VT-x
//! Each CVM vCPU owns a VMCS. While a CVM vCPU is running, its VMCS is the current VMCS of the physical processor.
//!
//! A VMCS can only be active on one processor at a time. Since a CVM vCPU may be scheduled to any processor, its VMCS
//! is cleared (`vmclear`) whenever the world is switched back to the subverted host. Therefore, the VMCS of a CVM vCPU
//! is always launched with `vmlaunch`. The contents of the VMCS persist across `vmclear` and `vmptrld`.
//!
//! The host-state area depends on the physical processor. It is copied from the VMCS of the subverted host upon every
//! switch to the CVM guest.

use alloc::{
	sync::{Arc, Weak},
	vec::Vec,
};
use core::{
	cmp::Ordering as CmpOrdering,
	ffi::c_void,
	ptr::{null_mut, read_volatile, write_volatile},
	slice,
	sync::atomic::Ordering,
};

use log::*;
use nvcvm::{interface::*, status::Status};
use pastey::paste;
use spin::{Mutex, RwLock};

use super::{VtHypervisor, VtVcpu, ept::*, ia32::msr::*, vmcs::*};
use crate::{
	cvm_core::x86::{CvmHvOps, CvmX86Vcpu},
	xpf_core::{
		asm::{crdr::*, msr::rdmsr, vt::*},
		nvbdk::*,
		x86::{
			caching::MEMORY_TYPE_WB,
			crdr::{Cr0, Cr4},
			interrupts::{DEBUG_FAULT_OR_TRAP, EventType, MACHINE_CHECK_ABORT, NMI_INTERRUPT, PAGE_FAULT},
			msr::{Efer, MSR_CSTAR, MSR_KERNEL_GS_BASE, MSR_LSTAR, MSR_SFMASK, MSR_STAR},
			xstate::BoxedXState,
		},
	},
};

const VT_CUSTOM_VCPU_LIMIT: usize = 256;

/// The power-on value of the `IA32_PAT` MSR.
const DEFAULT_PAT: u64 = 0x0007040600070406;

/// Exceptions that push an error code in protected mode.
const ERROR_CODE_EXCEPTIONS: u32 = (1 << 8) | (1 << 10) | (1 << 11) | (1 << 12) | (1 << 13) | (1 << 14) | (1 << 17) | (1 << 21);

/// Indices of the MSRs switched by the VM-Entry MSR-load list and the VM-Exit MSR-store list.
pub(super) const CV_MSR_STAR: usize = 0;
pub(super) const CV_MSR_LSTAR: usize = 1;
pub(super) const CV_MSR_CSTAR: usize = 2;
pub(super) const CV_MSR_SFMASK: usize = 3;
pub(super) const CV_MSR_KGSBASE: usize = 4;
const CV_MSR_COUNT: usize = 5;

/// The host-state fields copied from the VMCS of the subverted host. \
/// The VM-Exit MSR-load list restores the MSRs of the hypervisor, which are switched by the CVM vCPU.
const HOST_STATE_FIELDS: [usize; 25] = [
	HOST_CR0,
	HOST_CR3,
	HOST_CR4,
	HOST_ES_SELECTOR,
	HOST_CS_SELECTOR,
	HOST_SS_SELECTOR,
	HOST_DS_SELECTOR,
	HOST_FS_SELECTOR,
	HOST_GS_SELECTOR,
	HOST_TR_SELECTOR,
	HOST_FS_BASE,
	HOST_GS_BASE,
	HOST_TR_BASE,
	HOST_GDTR_BASE,
	HOST_IDTR_BASE,
	HOST_MSR_IA32_SYSENTER_CS,
	HOST_MSR_IA32_SYSENTER_ESP,
	HOST_MSR_IA32_SYSENTER_EIP,
	HOST_MSR_IA32_EFER,
	HOST_MSR_IA32_PAT,
	HOST_RSP,
	HOST_RIP,
	VMEXIT_MSR_LOAD_ADDRESS,
	VMEXIT_MSR_LOAD_COUNT,
	VMEXIT_CONTROLS,
];

pub struct VtCvHostVcpuState
{
	pub gpr: GprState,
	pub dr0: u64,
	pub dr1: u64,
	pub dr2: u64,
	pub dr3: u64,
	pub dr6: u64,
	pub cr2: u64,
	/// The XCR0 of the subverted host while a CVM vCPU is running.
	pub xcr0: u64,
	/// The extended states of the subverted host while a CVM vCPU is running.
	pub xstate: BoxedXState,
	pub from_vcpu: Option<(CvmHandle, u32)>,
}

impl Default for VtCvHostVcpuState
{
	fn default() -> Self
	{
		Self {
			gpr: GprState::default(),
			dr0: 0,
			dr1: 0,
			dr2: 0,
			dr3: 0,
			dr6: 0,
			cr2: 0,
			xcr0: 0,
			xstate: BoxedXState::null(),
			from_vcpu: None,
		}
	}
}

impl VtVcpu
{
	/// Copies the extended states between the XSAVE area on the stack top and the specified buffers.
	///
	/// The assembly part saves the extended states into the XSAVE area on the stack top upon VM-Exit,
	/// and restores them from the same area before resuming the guest. Therefore, swapping the contents
	/// of the area effectively switches the extended states.
	fn swap_xstate(&mut self, save_to: *mut u8, load_from: *const u8, size: usize)
	{
		let area: *mut u8 = self.get_stack_top().xsave_state.cast();
		unsafe {
			core::ptr::copy_nonoverlapping(area, save_to, size);
			core::ptr::copy_nonoverlapping(load_from, area, size);
		}
	}

	fn cv_xstate_size(&self, cvcpu: &VtCustomVcpu) -> usize
	{
		self.host_xsave.size().min(self.cv_host_save.xstate.size()).min(cvcpu.state.xsaves_state.size())
	}

	/// Switches the world from the subverted host to the CVM guest. \
	/// The cached context of the subverted host must be flushed before calling this method.
	pub(super) fn switch_world_to_guest(&mut self, cvcpu: &mut VtCustomVcpu)
	{
		// Synchronize the state from VPCB at first, so that the registers modified by the user hypervisor take effect.
		cvcpu.state.sync_from_vpcb(unsafe { &mut *cvcpu.vpcb });
		// The host-state area depends on the physical processor. Copy it from the VMCS of the subverted host.
		let mut host_state = [0usize; HOST_STATE_FIELDS.len()];
		for (v, &field) in host_state.iter_mut().zip(HOST_STATE_FIELDS.iter())
		{
			*v = unsafe { vmread_unchecked(field) };
		}
		// Save states not switched by VMCS.
		self.cv_host_save.gpr = self.get_stack_top().gpr_state;
		self.cv_host_save.xcr0 = self.get_stack_top().guest_xcr0;
		self.cv_host_save.dr0 = read_dr0();
		self.cv_host_save.dr1 = read_dr1();
		self.cv_host_save.dr2 = read_dr2();
		self.cv_host_save.dr3 = read_dr3();
		self.cv_host_save.dr6 = read_dr6();
		self.cv_host_save.cr2 = read_cr2();
		// Load states not switched by VMCS.
		self.get_stack_top_mut().gpr_state = cvcpu.state.gpr;
		// The GPRs of the vCPU live on the stack until the world is switched back to the host.
		cvcpu.gpr_state = &raw mut self.get_stack_top_mut().gpr_state;
		self.get_stack_top_mut().guest_xcr0 = cvcpu.state.xcrs.xcr0;
		write_dr0(cvcpu.state.drs.dr0);
		write_dr1(cvcpu.state.drs.dr1);
		write_dr2(cvcpu.state.drs.dr2);
		write_dr3(cvcpu.state.drs.dr3);
		write_dr6(cvcpu.state.drs.dr6);
		write_cr2(cvcpu.state.crs.cr2);
		// Switch the extended states. The assembly part will load them from the stack top.
		let size = self.cv_xstate_size(cvcpu);
		let host_buff = self.cv_host_save.xstate.as_mut_ptr();
		self.swap_xstate(host_buff, cvcpu.state.xsaves_state.as_ptr(), size);
		// Switch VMCS.
		if let VmxResult::Err(e) = unsafe { vmptrld(&raw const cvcpu.vmcs.phys) }
		{
			panic!("Failed to load the VMCS of CVM vCPU! Error: {e}");
		}
		if !cvcpu.vmcs_initialized
		{
			let hv: &VtHypervisor = unsafe { &*self.hypervisor.cast() };
			cvcpu.init_vmcs(hv);
		}
		// The exception bitmap may be changed by the user hypervisor while the vCPU is not running.
		vmwrite32(EXCEPTION_BITMAP, VtCustomVcpu::REQUIRED_EXCEPTION_BITMAP | cvcpu.user_exception_bitmap);
		for (&v, &field) in host_state.iter().zip(HOST_STATE_FIELDS.iter())
		{
			unsafe {
				vmwrite_unchecked(field, v);
			}
		}
		// Acknowledging interrupts on exit is not desired. The physical interrupt should remain pending,
		// so that the subverted host takes it as if the CVM guest never existed.
		let exit_ctrl =
			VmxExitControls::from_bits(host_state[HOST_STATE_FIELDS.len() - 1] as u32).with_acknowledge_interrupt_on_exit(false);
		vmwrite32(VMEXIT_CONTROLS, exit_ctrl.into_bits());
		cvcpu.cached_ctxt.reset();
		// Synchronize the state into VMCS.
		cvcpu.sync_to_vmcs();
		// Deliver the requested events.
		cvcpu.prepare_event_injection();
		cvcpu.cached_ctxt.flush();
		// The NMI taken by the host must be handled as soon as possible.
		if self.host_nmi.load(Ordering::Acquire)
		{
			cvcpu.cached_ctxt.request_nmi_window_now();
		}
		// Translations of the guest-physical addresses might be stale, since the mappings could be changed while the vCPU
		// was not running, or the vCPU was running on another processor. Invalidate them before entering the guest.
		let ivc = InveptContext::Single(cvcpu.eptp);
		unsafe {
			invept(&ivc);
		}
		let stack = self.get_stack_top_mut();
		stack.custom_vcpu = (&raw mut *cvcpu).cast();
		stack.flags.set_use_vmlaunch(true);
	}

	/// Switches the world from the CVM guest back to the subverted host.
	pub(super) fn switch_world_to_host(&mut self, cvcpu: &mut VtCustomVcpu)
	{
		cvcpu.cached_ctxt.flush();
		// Save states not switched by VMCS.
		// Note: the rsp on the stack is already loaded from VMCS by the exit handler.
		cvcpu.state.gpr = self.get_stack_top().gpr_state;
		cvcpu.gpr_state = null_mut();
		cvcpu.state.xcrs.xcr0 = self.get_stack_top().guest_xcr0;
		cvcpu.state.drs.dr0 = read_dr0();
		cvcpu.state.drs.dr1 = read_dr1();
		cvcpu.state.drs.dr2 = read_dr2();
		cvcpu.state.drs.dr3 = read_dr3();
		cvcpu.state.drs.dr6 = read_dr6();
		cvcpu.state.crs.cr2 = read_cr2();
		// Load states not switched by VMCS.
		self.get_stack_top_mut().gpr_state = self.cv_host_save.gpr;
		self.get_stack_top_mut().guest_xcr0 = self.cv_host_save.xcr0;
		write_dr0(self.cv_host_save.dr0);
		write_dr1(self.cv_host_save.dr1);
		write_dr2(self.cv_host_save.dr2);
		write_dr3(self.cv_host_save.dr3);
		write_dr6(self.cv_host_save.dr6);
		write_cr2(self.cv_host_save.cr2);
		// Switch the extended states. The assembly part will load them from the stack top.
		let size = self.cv_xstate_size(cvcpu);
		let host_buff = self.cv_host_save.xstate.as_ptr();
		self.swap_xstate(cvcpu.state.xsaves_state.as_mut_ptr(), host_buff, size);
		// Synchronize the state from VMCS.
		cvcpu.sync_from_vmcs();
		// Report the interruptibility of the vCPU.
		cvcpu.report_vcpu_state();
		// Synchronize the state into VPCB.
		cvcpu.state.sync_to_vpcb(unsafe { &mut *cvcpu.vpcb });
		// Switch VMCS. The VMCS of the CVM vCPU must be cleared so that it can be loaded on another processor.
		if let VmxResult::Err(e) = unsafe { vmclear(&raw const cvcpu.vmcs.phys) }
		{
			panic!("Failed to clear the VMCS of CVM vCPU! Error: {e}");
		}
		if let VmxResult::Err(e) = unsafe { vmptrld(&raw const self.vmcs.phys) }
		{
			panic!("Failed to load the VMCS of the subverted host! Error: {e}");
		}
		let stack = self.get_stack_top_mut();
		stack.custom_vcpu = null_mut();
		stack.flags.set_use_vmlaunch(false);
	}

	/// Unlocks the CVM vCPU which the world was just switched back from.
	pub(super) fn unlock_from_vcpu(&mut self)
	{
		if let Some((vm_handle, vcpu_id)) = self.cv_host_save.from_vcpu.take()
		{
			let hv: &VtHypervisor = unsafe { &*self.hypervisor.cast() };
			if let Some(Some(vm)) = hv.vm_list.read().get(vm_handle.0 as usize)
				&& let Some(Some(vcpu)) = vm.read().vcpus.read().get(vcpu_id as usize)
			{
				unsafe {
					vcpu.force_unlock();
				}
			}
		}
	}
}

pub struct VtCustomVcpu
{
	/// The processor state of the vCPU.
	pub state: CvmX86Vcpu,
	pub shared: Weak<RwLock<VtCustomVmSharedState>>,
	/// The VMCS of the vCPU.
	vmcs: MemoryDescriptor<1, c_void>,
	vmcs_initialized: bool,
	/// The VPCB of the vCPU.
	pub(super) vpcb: *mut Vpcb,
	/// The GPR state on the stack of the host vCPU while this vCPU is running. Null if this vCPU is not running.
	gpr_state: *mut GprState,
	/// The MSRs switched upon VM-Entry and VM-Exit. It serves as both the VM-Entry MSR-load list and the VM-Exit MSR-store list.
	pub(super) msr_auto: [VmxMsrAutoItem; CV_MSR_COUNT],
	pub(super) cached_ctxt: CachedExitContext,
	/// The EPT pointer of the vCPU.
	eptp: u64,
	/// The virtual CR8 (i.e.: TPR) of the vCPU. CR8 accesses are intercepted so that the physical TPR is not touched.
	pub(super) cr8: u64,
	/// The event requested by the user hypervisor, yet to be delivered, along with its error code and payload.
	pub(super) pending_event: Option<(VmxEntryInterruptionInformation, u32, u64)>,
	/// Deliver `cpuid` instructions to the user hypervisor.
	pub(super) intercept_cpuid: bool,
	/// Exceptions to be delivered to the user hypervisor.
	pub(super) user_exception_bitmap: u32,
	current_as_id: u32,
}

unsafe impl Send for VtCustomVcpu {}
unsafe impl Sync for VtCustomVcpu {}

/// Converts the segment attributes of CVM interface into VMX access rights.
fn attrib_to_access_rights(seg: &SegmentRegister) -> u32
{
	let mut ar = SegmentAccessRights::from_bits(seg.attrib as u32 & 0xF0FF);
	if !ar.present()
	{
		ar.set_unusable(true);
	}
	else if ar.descriptor_type()
	{
		// Intel VT-x requires usable code and data segments to be accessed.
		// The processor sets the accessed bit upon loading the segment anyway.
		ar.set_segment_type(ar.segment_type() | 1);
	}
	ar.into_bits()
}

/// Converts the VMX access rights into segment attributes of CVM interface.
fn access_rights_to_attrib(ar: u32) -> u16
{
	let ar = SegmentAccessRights::from_bits(ar);
	let attrib = (ar.into_bits() & 0xF0FF) as u16;
	if ar.unusable() { attrib & !0x80 } else { attrib }
}

/// Reads the CR0 fixed bits that the CVM guest cannot control. Unrestricted guests are allowed to clear PE and PG.
fn cr0_fixed_bits() -> (u64, u64)
{
	let fixed0 = Cr0::from_bits(rdmsr(MSR_VMX_CR0_FIXED0)).with_pe(false).with_pg(false).into_bits();
	let fixed1 = rdmsr(MSR_VMX_CR0_FIXED1);
	(fixed0, fixed1)
}

/// Reads the CR4 fixed bits that the CVM guest cannot control. CR4.MCE is always set for the sake of the host.
pub(super) fn cr4_fixed_bits() -> (u64, u64)
{
	let fixed0 = rdmsr(MSR_VMX_CR4_FIXED0) | Cr4::new().with_mce(true).into_bits();
	let fixed1 = rdmsr(MSR_VMX_CR4_FIXED1);
	(fixed0, fixed1)
}

impl VtCustomVcpu
{
	fn new(shared: &Arc<RwLock<VtCustomVmSharedState>>, vpcb: *mut Vpcb) -> Result<Self, Status>
	{
		let Some(vmcs) = MemoryDescriptor::alloc()
		else
		{
			error!("Failed to allocate VMCS for CVM vCPU!");
			return Err(Status::INSUFFICIENT_RESOURCES);
		};
		let state = CvmX86Vcpu::new()?;
		unsafe {
			memset(vmcs.virt, 0, PAGE_SIZE);
			memset(vpcb.cast(), 0, PAGE_SIZE);
			vmcs.virt.cast::<u32>().write(VmxBasicMsr::read().revision_id());
		}
		// Initialize the launch state of the VMCS.
		if let VmxResult::Err(e) = unsafe { vmclear(&raw const vmcs.phys) }
		{
			error!("Failed to clear the VMCS of CVM vCPU! Error: {e}");
			return Err(Status::UNSUCCESSFUL);
		}
		let eptp = {
			let shared_lk = shared.read();
			let mut eptp = VmxEptPointer::from(0);
			eptp.set_page_walk_length(3);
			eptp.set_ept_memory_type(MEMORY_TYPE_WB as u64);
			eptp.set_eptp_pa(shared_lk.builtin_eptm[CVM_MAPPING_ASID_DEFAULT as usize].pml4e.phys >> PAGE_4KB_SHIFT);
			eptp.into_bits()
		};
		let vcpu = Self {
			state,
			shared: Arc::downgrade(shared),
			vmcs,
			vmcs_initialized: false,
			vpcb,
			gpr_state: null_mut(),
			msr_auto: [
				VmxMsrAutoItem::new(MSR_STAR, 0),
				VmxMsrAutoItem::new(MSR_LSTAR, 0),
				VmxMsrAutoItem::new(MSR_CSTAR, 0),
				VmxMsrAutoItem::new(MSR_SFMASK, 0),
				VmxMsrAutoItem::new(MSR_KERNEL_GS_BASE, 0),
			],
			cached_ctxt: CachedExitContext::default(),
			eptp,
			cr8: 0,
			pending_event: None,
			intercept_cpuid: false,
			user_exception_bitmap: 0,
			current_as_id: CVM_MAPPING_ASID_DEFAULT,
		};
		vcpu.state.sync_to_vpcb(unsafe { &mut *vpcb });
		Ok(vcpu)
	}

	/// Exceptions that must always be intercepted for scheduler's sake.
	pub(super) const REQUIRED_EXCEPTION_BITMAP: u32 = 1 << MACHINE_CHECK_ABORT;

	/// Initializes the control fields of the VMCS. The VMCS must be current.
	fn init_vmcs(&mut self, hv: &VtHypervisor)
	{
		let true_msr = VmxBasicMsr::read().use_true_msr();
		// Pin-Based VM-Execution Controls: physical interrupts and NMIs belong to the host.
		let pin_ctrl_msr = VmxPinBasedCtrlMsr::read(true_msr);
		let mut pin_ctrl =
			VmxPinBasedControls::new().with_external_interrupt_exiting(true).with_nmi_exiting(true).with_virtual_nmi(true);
		pin_ctrl |= pin_ctrl_msr.get_allowed0();
		pin_ctrl &= pin_ctrl_msr.get_allowed1();
		vmwrite32(PIN_BASED_VM_EXECUTION_CONTROLS, pin_ctrl.into_bits());
		// Primary Processor-Based VM-Execution Controls
		let proc_ctrl_msr = VmxPriProcCtrlMsr::read(true_msr);
		let mut proc_ctrl = VmxPrimaryProcessorControls::new()
			.with_hlt_exiting(true)
			.with_cr8_load_exiting(true)
			.with_cr8_store_exiting(true)
			.with_unconditional_io_exiting(true)
			.with_use_msr_bitmap(true)
			.with_activate_secondary_controls(true);
		proc_ctrl |= proc_ctrl_msr.get_allowed0();
		proc_ctrl &= proc_ctrl_msr.get_allowed1();
		vmwrite32(PRIMARY_PROCESSOR_BASED_VM_EXECUTION_CONTROLS, proc_ctrl.into_bits());
		self.cached_ctxt.write_proc_ctrl1(proc_ctrl);
		// Secondary Processor-Based VM-Execution Controls
		let proc_ctrl2_msr = VmxSecProcCtrlMsr::read();
		let mut proc_ctrl2 = VmxSecondaryProcessorControls::new()
			.with_enable_ept(true)
			.with_unrestricted_guest(true)
			.with_enable_rdtscp(true)
			.with_enable_invpcid(true)
			.with_enable_xsaves_xrstors(true);
		proc_ctrl2 |= proc_ctrl2_msr.get_allowed0();
		proc_ctrl2 &= proc_ctrl2_msr.get_allowed1();
		vmwrite32(SECONDARY_PROCESSOR_BASED_VM_EXECUTION_CONTROLS, proc_ctrl2.into_bits());
		if proc_ctrl2.enable_xsaves_xrstors()
		{
			vmwrite64(XSS_EXITING_BITMAP, 0);
		}
		// VM-Entry Controls. The "IA-32e mode guest" control is updated upon every VM-Entry.
		let entry_ctrl_msr = VmxEntryCtrlMsr::read(true_msr);
		let mut entry_ctrl = VmxEntryControls::new().with_load_debug_controls(true).with_load_efer(true).with_load_pat(true);
		entry_ctrl |= entry_ctrl_msr.get_allowed0();
		entry_ctrl &= entry_ctrl_msr.get_allowed1();
		vmwrite32(VMENTRY_CONTROLS, entry_ctrl.into_bits());
		// Page-Faults and CR3-targets. The exception bitmap is written upon every VM-Entry.
		vmwrite32(PAGE_FAULT_ERROR_CODE_MASK, 0);
		vmwrite32(PAGE_FAULT_ERROR_CODE_MATCH, 0);
		vmwrite32(CR3_TARGET_COUNT, 0);
		// Control Register Masks. The masked bits are those the CVM guest cannot control.
		let (cr0_fixed0, cr0_fixed1) = cr0_fixed_bits();
		let (cr4_fixed0, cr4_fixed1) = cr4_fixed_bits();
		vmwriteptr(CR0_GUEST_HOST_MASK, (cr0_fixed0 | (!cr0_fixed1 & u32::MAX as u64)) as usize);
		vmwriteptr(CR4_GUEST_HOST_MASK, (cr4_fixed0 | !cr4_fixed1) as usize);
		// Intercept all MSRs.
		vmwrite64(ADDRESS_OF_MSR_BITMAP, hv.cvm_msr_bitmap.phys);
		// Memory Virtualization
		vmwrite64(EPT_POINTER, self.eptp);
		vmwrite64(VMCS_LINK_POINTER, u64::MAX);
		// Guest states that are not specified by the user hypervisor.
		vmwrite32(GUEST_INTERRUPTIBILITY_STATE, 0);
		vmwrite32(GUEST_ACTIVITY_STATE, ActivityState::ACTIVE);
		vmwriteptr(GUEST_PENDING_DEBUG_EXCEPTIONS, 0);
		vmwrite64(GUEST_MSR_IA32_DEBUG_CTRL, 0);
		vmwrite64(GUEST_MSR_IA32_PAT, DEFAULT_PAT);
		vmwrite32(VMENTRY_INTERRUPTION_INFORMATION_FIELD, 0);
		self.vmcs_initialized = true;
	}

	fn sync_from_vmcs(&mut self)
	{
		// Note: GPRs (including rsp) are synchronized into `self.state.gpr` by `switch_world_to_host`.
		self.state.rflags = vmreadptr(GUEST_RFLAGS).unwrap() as u64;
		self.state.rip = vmreadptr(GUEST_RIP).unwrap() as u64;

		macro_rules! read_seg {
			($name:tt) => {
				paste! {
					self.state.seg.$name = SegmentRegister {
						selector: vmread16([<GUEST_ $name:upper _SELECTOR>]).unwrap(),
						attrib: access_rights_to_attrib(vmread32([<GUEST_ $name:upper _ACCESS_RIGHTS>]).unwrap()),
						limit: vmread32([<GUEST_ $name:upper _LIMIT>]).unwrap(),
						base: vmreadptr([<GUEST_ $name:upper _BASE>]).unwrap() as u64,
					};
				}
			};
		}
		read_seg!(es);
		read_seg!(cs);
		read_seg!(ss);
		read_seg!(ds);
		read_seg!(fs);
		read_seg!(gs);
		read_seg!(ldtr);
		read_seg!(tr);
		self.state.seg.gdtr.base = vmreadptr(GUEST_GDTR_BASE).unwrap() as u64;
		self.state.seg.gdtr.limit = vmread32(GUEST_GDTR_LIMIT).unwrap();
		self.state.seg.idtr.base = vmreadptr(GUEST_IDTR_BASE).unwrap() as u64;
		self.state.seg.idtr.limit = vmread32(GUEST_IDTR_LIMIT).unwrap();

		self.state.crs.cr0 = self.read_guest_cr0();
		self.state.crs.cr3 = vmreadptr(GUEST_CR3).unwrap() as u64;
		self.state.crs.cr4 = self.read_guest_cr4();
		self.state.crs.cr8 = self.cr8;

		self.state.drs.dr7 = vmreadptr(GUEST_DR7).unwrap() as u64;

		self.state.msrs.efer = vmread64(GUEST_MSR_IA32_EFER).unwrap();
		self.state.msrs.star = self.msr_auto[CV_MSR_STAR].data;
		self.state.msrs.lstar = self.msr_auto[CV_MSR_LSTAR].data;
		self.state.msrs.cstar = self.msr_auto[CV_MSR_CSTAR].data;
		self.state.msrs.sfmask = self.msr_auto[CV_MSR_SFMASK].data;
		self.state.msrs.gsswap = self.msr_auto[CV_MSR_KGSBASE].data;
		self.state.msrs.sysenter_cs = vmread32(GUEST_MSR_IA32_SYSENTER_CS).unwrap() as u64;
		self.state.msrs.sysenter_esp = vmreadptr(GUEST_MSR_IA32_SYSENTER_ESP).unwrap() as u64;
		self.state.msrs.sysenter_eip = vmreadptr(GUEST_MSR_IA32_SYSENTER_EIP).unwrap() as u64;
	}

	fn sync_to_vmcs(&mut self)
	{
		vmwriteptr(GUEST_RSP, self.state.gpr.rsp as usize);
		vmwriteptr(GUEST_RFLAGS, self.state.rflags as usize);
		vmwriteptr(GUEST_RIP, self.state.rip as usize);

		macro_rules! write_seg {
			($name:tt) => {
				paste! {
					let seg = &self.state.seg.$name;
					vmwrite16([<GUEST_ $name:upper _SELECTOR>], seg.selector);
					vmwrite32([<GUEST_ $name:upper _ACCESS_RIGHTS>], attrib_to_access_rights(seg));
					vmwrite32([<GUEST_ $name:upper _LIMIT>], seg.limit);
					vmwriteptr([<GUEST_ $name:upper _BASE>], seg.base as usize);
				}
			};
		}
		write_seg!(es);
		write_seg!(cs);
		write_seg!(ss);
		write_seg!(ds);
		write_seg!(fs);
		write_seg!(gs);
		write_seg!(ldtr);
		{
			// The TR must be a busy TSS.
			let tr = &self.state.seg.tr;
			let mut ar = SegmentAccessRights::from_bits(attrib_to_access_rights(tr));
			ar.set_segment_type(ar.segment_type() | 2);
			vmwrite16(GUEST_TR_SELECTOR, tr.selector);
			vmwrite32(GUEST_TR_ACCESS_RIGHTS, ar.into_bits());
			vmwrite32(GUEST_TR_LIMIT, tr.limit);
			vmwriteptr(GUEST_TR_BASE, tr.base as usize);
		}
		vmwriteptr(GUEST_GDTR_BASE, self.state.seg.gdtr.base as usize);
		vmwrite32(GUEST_GDTR_LIMIT, self.state.seg.gdtr.limit);
		vmwriteptr(GUEST_IDTR_BASE, self.state.seg.idtr.base as usize);
		vmwrite32(GUEST_IDTR_LIMIT, self.state.seg.idtr.limit);

		self.write_guest_cr0(self.state.crs.cr0);
		vmwriteptr(GUEST_CR3, self.state.crs.cr3 as usize);
		self.write_guest_cr4(self.state.crs.cr4);
		self.cr8 = self.state.crs.cr8 & 0xF;

		vmwriteptr(GUEST_DR7, self.state.drs.dr7 as usize);

		vmwrite64(GUEST_MSR_IA32_EFER, self.state.msrs.efer);
		self.update_ia32e_mode(Efer::from_bits(self.state.msrs.efer).lma());
		self.msr_auto[CV_MSR_STAR].data = self.state.msrs.star;
		self.msr_auto[CV_MSR_LSTAR].data = self.state.msrs.lstar;
		self.msr_auto[CV_MSR_CSTAR].data = self.state.msrs.cstar;
		self.msr_auto[CV_MSR_SFMASK].data = self.state.msrs.sfmask;
		self.msr_auto[CV_MSR_KGSBASE].data = self.state.msrs.gsswap;
		vmwrite32(GUEST_MSR_IA32_SYSENTER_CS, self.state.msrs.sysenter_cs as u32);
		vmwriteptr(GUEST_MSR_IA32_SYSENTER_ESP, self.state.msrs.sysenter_esp as usize);
		vmwriteptr(GUEST_MSR_IA32_SYSENTER_EIP, self.state.msrs.sysenter_eip as usize);
		// The vCPU structure does not move while the vCPU is running, but it may move between runs.
		let msr_list = unsafe { noir_get_physical_address(self.msr_auto.as_mut_ptr().cast()) };
		vmwrite32(VMENTRY_MSR_LOAD_COUNT, CV_MSR_COUNT as u32);
		vmwrite64(VMENTRY_MSR_LOAD_ADDRESS, msr_list);
		vmwrite32(VMEXIT_MSR_STORE_COUNT, CV_MSR_COUNT as u32);
		vmwrite64(VMEXIT_MSR_STORE_ADDRESS, msr_list);
		self.load_pdptes();
	}

	/// Loads the PDPTEs into VMCS if the vCPU uses PAE paging. With EPT, the processor loads PDPTEs from VMCS on VM-Entry.
	pub(super) fn load_pdptes(&mut self)
	{
		let cr0 = Cr0::from_bits(vmreadptr(GUEST_CR0).unwrap() as u64);
		let cr4 = Cr4::from_bits(vmreadptr(GUEST_CR4).unwrap() as u64);
		let efer = Efer::from_bits(vmread64(GUEST_MSR_IA32_EFER).unwrap());
		if !(cr0.pg() && cr4.pae() && !efer.lma())
		{
			return;
		}
		let pdpt_gpa = (vmreadptr(GUEST_CR3).unwrap() as u64) & !0x1F;
		let mut pdptes = [0u64; 4];
		for (i, pdpte) in pdptes.iter_mut().enumerate()
		{
			if let Some((hpa, _, _)) = self.translate(pdpt_gpa + (i as u64) * 8)
			{
				*pdpte = unsafe { (hpa as *const u64).read_volatile() };
			}
		}
		vmwrite64(GUEST_PDPTE0, pdptes[0]);
		vmwrite64(GUEST_PDPTE1, pdptes[1]);
		vmwrite64(GUEST_PDPTE2, pdptes[2]);
		vmwrite64(GUEST_PDPTE3, pdptes[3]);
	}

	/// Updates the "IA-32e mode guest" VM-Entry control. It must equal to `EFER.LMA` of the guest.
	pub(super) fn update_ia32e_mode(&mut self, lma: bool)
	{
		let entry_ctrl = VmxEntryControls::from_bits(vmread32(VMENTRY_CONTROLS).unwrap()).with_ia32e_mode_guest(lma);
		vmwrite32(VMENTRY_CONTROLS, entry_ctrl.into_bits());
	}

	/// Reads the CR0 as seen by the guest.
	pub(super) fn read_guest_cr0(&self) -> u64
	{
		let real = vmreadptr(GUEST_CR0).unwrap() as u64;
		let shadow = vmreadptr(CR0_READ_SHADOW).unwrap() as u64;
		let mask = vmreadptr(CR0_GUEST_HOST_MASK).unwrap() as u64;
		(real & !mask) | (shadow & mask)
	}

	/// Writes the CR0 as seen by the guest. The bits the guest cannot control are fixed.
	pub(super) fn write_guest_cr0(&mut self, value: u64)
	{
		let (fixed0, fixed1) = cr0_fixed_bits();
		vmwriteptr(CR0_READ_SHADOW, value as usize);
		vmwriteptr(GUEST_CR0, ((value | fixed0) & fixed1) as usize);
	}

	/// Reads the CR4 as seen by the guest.
	pub(super) fn read_guest_cr4(&self) -> u64
	{
		let real = vmreadptr(GUEST_CR4).unwrap() as u64;
		let shadow = vmreadptr(CR4_READ_SHADOW).unwrap() as u64;
		let mask = vmreadptr(CR4_GUEST_HOST_MASK).unwrap() as u64;
		(real & !mask) | (shadow & mask)
	}

	/// Writes the CR4 as seen by the guest. The bits the guest cannot control are fixed.
	pub(super) fn write_guest_cr4(&mut self, value: u64)
	{
		let (fixed0, fixed1) = cr4_fixed_bits();
		vmwriteptr(CR4_READ_SHADOW, value as usize);
		vmwriteptr(GUEST_CR4, ((value | fixed0) & fixed1) as usize);
	}

	/// Checks if the vCPU is able to accept a maskable interrupt right now.
	pub(super) fn is_interruptible(&mut self) -> bool
	{
		let interruptibility = self.cached_ctxt.interruptibility();
		self.cached_ctxt.rflags().r#if() && !interruptibility.blocking_by_sti() && !interruptibility.blocking_by_mov_ss()
	}

	/// Checks if the vCPU is able to accept an NMI right now.
	fn is_nmi_injectable(&mut self) -> bool
	{
		let interruptibility = self.cached_ctxt.interruptibility();
		!interruptibility.blocking_by_nmi() && !interruptibility.blocking_by_sti() && !interruptibility.blocking_by_mov_ss()
	}

	/// Checks if an event is already scheduled for the next VM-Entry. (e.g.: re-injection of an event whose delivery was interrupted)
	pub(super) fn is_injecting(&self) -> bool
	{
		VmxEntryInterruptionInformation::from_bits(vmread32(VMENTRY_INTERRUPTION_INFORMATION_FIELD).unwrap()).valid()
	}

	/// Requests a VM-Exit as soon as the vCPU is able to accept a maskable interrupt.
	pub(super) fn arm_interrupt_window(&mut self)
	{
		self.cached_ctxt.get_proc_ctrl1_mut().set_interrupt_window_exiting(true);
	}

	/// Cancels the request of VM-Exit for interrupt window.
	pub(super) fn disarm_interrupt_window(&mut self)
	{
		self.cached_ctxt.get_proc_ctrl1_mut().set_interrupt_window_exiting(false);
	}

	/// Requests a VM-Exit as soon as the vCPU is able to accept an NMI.
	pub(super) fn arm_nmi_window(&mut self)
	{
		self.cached_ctxt.get_proc_ctrl1_mut().set_nmi_window_exiting(true);
	}

	/// Writes the event into VMCS so that it will be delivered upon the next VM-Entry.
	pub(super) fn inject_requested_event(&mut self, event: VmxEntryInterruptionInformation, error_code: u32, payload: u64)
	{
		let mut event = event;
		if event.interruption_type() == EventType::HardwareException as u32
		{
			// Some exceptions carry a payload that must be loaded prior to delivery.
			match event.vector()
			{
				PAGE_FAULT => write_cr2(payload),
				DEBUG_FAULT_OR_TRAP => write_dr6(payload),
				_ =>
				{}
			}
			// Exceptions push error codes in protected mode only.
			let pe = Cr0::from_bits(vmreadptr(GUEST_CR0).unwrap() as u64).pe();
			event.set_deliver_error_code(pe && ERROR_CODE_EXCEPTIONS & (1 << event.vector()) != 0);
		}
		else
		{
			event.set_deliver_error_code(false);
		}
		if event.deliver_error_code()
		{
			vmwrite32(VMENTRY_EXCEPTION_ERROR_CODE, error_code);
		}
		// Software interrupts return to the current rip. (Zero-length injection is checked when the event is requested)
		vmwrite32(VMENTRY_INSTRUCTION_LENGTH, 0);
		vmwrite32(VMENTRY_INTERRUPTION_INFORMATION_FIELD, event.into_bits());
		// The injected event wakes the guest from HLT state.
		vmwrite32(GUEST_ACTIVITY_STATE, ActivityState::ACTIVE);
	}

	/// Delivers the pending event if the vCPU is able to accept it. Otherwise, request a VM-Exit when it is able to.
	/// Returns `true` if the pending event is delivered.
	pub(super) fn try_deliver_pending_event(&mut self) -> bool
	{
		let Some((event, error_code, payload)) = self.pending_event
		else
		{
			return false;
		};
		match event.interruption_type()
		{
			t if t == EventType::ExternalInterrupt as u32 && !self.is_interruptible() =>
			{
				self.arm_interrupt_window();
				false
			}
			t if t == EventType::NonMaskableInterrupt as u32 && !self.is_nmi_injectable() =>
			{
				self.arm_nmi_window();
				false
			}
			_ =>
			{
				self.inject_requested_event(event, error_code, payload);
				self.pending_event = None;
				true
			}
		}
	}

	/// Delivers the events requested by the user hypervisor. It must be called right before VM-Entry.
	fn prepare_event_injection(&mut self)
	{
		let request_window = unsafe { read_volatile(&raw const (*self.vpcb).request_interrupt_window) };
		{
			let proc_ctrl = self.cached_ctxt.get_proc_ctrl1_mut();
			proc_ctrl.set_interrupt_window_exiting(false);
			proc_ctrl.set_nmi_window_exiting(false);
		}
		if self.is_injecting()
		{
			// An event is already scheduled (e.g.: re-injection of an event whose delivery was interrupted).
			// Defer the requested event until the vCPU is able to accept it.
			if self.pending_event.is_some() || request_window
			{
				self.arm_interrupt_window();
			}
			return;
		}
		if self.pending_event.is_some() && !self.try_deliver_pending_event()
		{
			return;
		}
		if request_window
		{
			self.arm_interrupt_window();
		}
	}

	/// Reports the interruptibility of the vCPU into the VPCB.
	fn report_vcpu_state(&mut self)
	{
		let interruptibility = self.cached_ctxt.interruptibility();
		let shadow = interruptibility.blocking_by_sti() || interruptibility.blocking_by_mov_ss();
		let state = CvmVcpuStateFlags::new()
			.with_interrupt_shadow(shadow)
			.with_interruptible(self.is_interruptible())
			.with_event_pending(self.pending_event.is_some());
		self.vpcb_mut().vcpu_state = state;
	}

	/// Consumes the rescission request from the user hypervisor.
	pub(super) fn take_rescission(&mut self) -> bool
	{
		unsafe {
			let p = &raw mut (*self.vpcb).request_rescission;
			let r = read_volatile(p);
			if r
			{
				write_volatile(p, false);
			}
			r
		}
	}

	/// Requests an event to be delivered to the vCPU.
	pub(super) fn request_event(&mut self, event: &CvmRequestedEvent) -> Result<(), Status>
	{
		if self.pending_event.is_some()
		{
			return Err(Status::EVENT_PENDING);
		}
		let info = event.info;
		let (vector, event_type, has_error_code) = match info.r#type()
		{
			CVM_EVENT_TYPE_EXTERNAL_INTERRUPT => (info.vector(), EventType::ExternalInterrupt, false),
			CVM_EVENT_TYPE_NMI => (NMI_INTERRUPT, EventType::NonMaskableInterrupt, false),
			CVM_EVENT_TYPE_HARDWARE_EXCEPTION =>
			{
				// Vector 2 is NMI rather than an exception. Vectors above 31 are not exceptions.
				if info.vector() >= 32 || info.vector() == NMI_INTERRUPT
				{
					return Err(Status::INVALID_PARAMETER);
				}
				(info.vector(), EventType::HardwareException, info.has_error_code())
			}
			CVM_EVENT_TYPE_SOFTWARE_INTERRUPT =>
			{
				// The software interrupt returns to the current rip, which requires zero-length injection.
				if !VmxMiscMsr::read().allow_null_injection()
				{
					return Err(Status::NOT_IMPLEMENTED);
				}
				(info.vector(), EventType::SoftwareInterrupt, false)
			}
			_ => return Err(Status::INVALID_PARAMETER),
		};
		if info.has_error_code() && !has_error_code
		{
			return Err(Status::INVALID_PARAMETER);
		}
		let evt = VmxEntryInterruptionInformation::new()
			.with_vector(vector)
			.with_interruption_type(event_type as u32)
			.with_deliver_error_code(has_error_code)
			.with_valid(true);
		self.pending_event = Some((evt, event.error_code, event.payload));
		Ok(())
	}

	/// Sets an option of the vCPU.
	pub(super) fn set_option(&mut self, option: u32, value: u64) -> Result<(), Status>
	{
		match option
		{
			CVM_VCPU_OPTION_INTERCEPT_CPUID =>
			{
				self.intercept_cpuid = value != 0;
				Ok(())
			}
			CVM_VCPU_OPTION_INTERCEPT_EXCEPTIONS =>
			{
				// Exceptions intercepted for scheduler's sake cannot be handled by the user hypervisor.
				let Ok(bitmap) = u32::try_from(value)
				else
				{
					return Err(Status::INVALID_PARAMETER);
				};
				if bitmap & Self::REQUIRED_EXCEPTION_BITMAP != 0
				{
					return Err(Status::INVALID_PARAMETER);
				}
				// The VMCS is not current while the vCPU is not running. The bitmap is applied upon the next VM-Entry.
				self.user_exception_bitmap = bitmap;
				Ok(())
			}
			_ => Err(Status::INVALID_PARAMETER),
		}
	}

	/// Returns the GPR state of the vCPU, wherever it currently lives.
	#[inline(always)]
	pub(super) fn gpr(&self) -> &GprState
	{
		if self.gpr_state.is_null() { &self.state.gpr } else { unsafe { &*self.gpr_state } }
	}

	/// Returns the mutable GPR state of the vCPU, wherever it currently lives.
	#[inline(always)]
	pub(super) fn gpr_mut(&mut self) -> &mut GprState
	{
		if self.gpr_state.is_null() { &mut self.state.gpr } else { unsafe { &mut *self.gpr_state } }
	}

	pub(super) fn vpcb_mut<'a>(&mut self) -> &'a mut Vpcb
	{
		unsafe { &mut *self.vpcb }
	}

	pub(super) fn translate(&self, gpa: u64) -> Option<(u64, bool, bool)>
	{
		let shared = self.shared.upgrade()?;
		let shared_lk = shared.read();
		let eptm = shared_lk.get_eptm(self.current_as_id)?;
		eptm.translate(gpa)
	}

	/// Advances the rip of the vCPU by the length of the instruction that caused the VM-Exit.
	pub(super) fn advance_rip(&mut self)
	{
		let len = self.cached_ctxt.exit_instruction_length();
		self.cached_ctxt.advance_rip(len);
	}

	/// Returns the rip of the next instruction.
	pub(super) fn next_rip(&mut self) -> u64
	{
		self.cached_ctxt.rip + self.cached_ctxt.exit_instruction_length() as u64
	}
}

pub struct VtCustomVmSharedState
{
	/// Built-in EPTMs have a fixed number of them, so use a slice to contain them. \
	/// Any vCPU must hold EPT Manager with shared access before running. \
	/// To set mapping, the EPT Manager must be held with exclusive access.
	pub builtin_eptm: [VtCustomEptManager; CVM_MAPPING_ASID_RESERVED_START as usize],
	/// Customized EPTMs have a dynamic number of them, so use a vector to contain them.
	pub custom_as_eptm: Vec<VtCustomEptManager>,
}

impl VtCustomVmSharedState
{
	pub(super) fn get_eptm(&self, as_id: u32) -> Option<&VtCustomEptManager>
	{
		match as_id
		{
			CVM_MAPPING_ASID_DEFAULT..CVM_MAPPING_ASID_RESERVED_START => Some(&self.builtin_eptm[as_id as usize]),
			CVM_MAPPING_ASID_FREE_START..=u32::MAX => self.custom_as_eptm.get((as_id - CVM_MAPPING_ASID_FREE_START) as usize),
			_ => None,
		}
	}

	pub(super) fn get_eptm_mut(&mut self, as_id: u32) -> Option<&mut VtCustomEptManager>
	{
		match as_id
		{
			CVM_MAPPING_ASID_DEFAULT..CVM_MAPPING_ASID_RESERVED_START => Some(&mut self.builtin_eptm[as_id as usize]),
			CVM_MAPPING_ASID_FREE_START..=u32::MAX => self.custom_as_eptm.get_mut((as_id - CVM_MAPPING_ASID_FREE_START) as usize),
			_ => None,
		}
	}
}

unsafe impl Send for VtCustomVmSharedState {}
unsafe impl Sync for VtCustomVmSharedState {}

type VtCustomVcpuLockedList = Arc<RwLock<Vec<Option<Arc<Mutex<VtCustomVcpu>>>>>>;

pub struct VtCustomVm
{
	pub vcpus: VtCustomVcpuLockedList,
	pub shared_state: Arc<RwLock<VtCustomVmSharedState>>,
}

unsafe impl Send for VtCustomVm {}
unsafe impl Sync for VtCustomVm {}

impl VtCustomVm
{
	fn new() -> Result<Self, Status>
	{
		let (Some(def_eptm), Some(smm_eptm)) = (VtCustomEptManager::new(), VtCustomEptManager::new())
		else
		{
			return Err(Status::INSUFFICIENT_RESOURCES);
		};
		let shared_arc: Arc<RwLock<VtCustomVmSharedState>> =
			Arc::try_new(RwLock::new(VtCustomVmSharedState { builtin_eptm: [def_eptm, smm_eptm], custom_as_eptm: Vec::new() }))?;
		Ok(Self { vcpus: Arc::new(RwLock::new(Vec::new())), shared_state: shared_arc })
	}
}

pub type VtCustomVmLockedList = Arc<RwLock<Vec<Option<Arc<RwLock<VtCustomVm>>>>>>;

impl CvmHvOps for VtHypervisor
{
	fn create_vm(&self) -> Result<CvmHandle, Status>
	{
		let mut vm_list_lk = self.vm_list.write();
		// Search for a handle which points to a `None`.
		let handle = match vm_list_lk.iter().position(|vm| vm.is_none())
		{
			Some(i) => i,
			None =>
			{
				// Cannot recycle a released handle. Reserve a spot for the handle.
				if let Err(e) = vm_list_lk.try_reserve(1)
				{
					error!("Failed to reserve spot for VM Handle-Table! Reason: {e}");
					return Err(Status::INSUFFICIENT_RESOURCES);
				}
				vm_list_lk.len()
			}
		};
		let vm = Some(Arc::new(RwLock::new(VtCustomVm::new()?)));
		if handle < vm_list_lk.len()
		{
			// Recycle the released handle.
			vm_list_lk[handle] = vm;
		}
		else
		{
			// Because we have previously reserved a spot, this push won't panic.
			vm_list_lk.push(vm);
		}
		Ok(CvmHandle(handle as u32))
	}

	fn delete_vm(&self, vm: CvmHandle) -> Result<(), Status>
	{
		match self.vm_list.write().get_mut(vm.0 as usize)
		{
			Some(vm) =>
			{
				*vm = None;
				Ok(())
			}
			None => Err(Status::INVALID_PARAMETER),
		}
	}

	fn create_vcpu(&self, vm: CvmHandle, vcpu_id: u32, vpcb_hpa: u64) -> Result<(), Status>
	{
		let vcpu_id = vcpu_id as usize;
		let vm_list_lk = self.vm_list.read();
		let Some(Some(vm)) = vm_list_lk.get(vm.0 as usize)
		else
		{
			error!("The VM Handle ({}) is invalid!", vm.0);
			return Err(Status::INVALID_PARAMETER);
		};
		if vcpu_id >= VT_CUSTOM_VCPU_LIMIT
		{
			error!("The vCPU ID ({vcpu_id}) exceeds the limit!");
			return Err(Status::INVALID_PARAMETER);
		}
		let vm_lk = vm.read();
		let mut vcpu_list_lk = vm_lk.vcpus.write();
		if vcpu_id >= vcpu_list_lk.len()
		{
			// The vCPU ID is greater than the list. Reserve space and fill the new area with None.
			let new_len = vcpu_id + 1;
			let additional = new_len - vcpu_list_lk.len();
			vcpu_list_lk.try_reserve(additional)?;
			vcpu_list_lk.resize_with(new_len, || None);
		}
		if vcpu_list_lk[vcpu_id].is_some()
		{
			return Err(Status::VCPU_ALREADY_CREATED);
		}
		info!("Using VPCB 0x{vpcb_hpa:X} for vCPU {vcpu_id}...");
		vcpu_list_lk[vcpu_id] = Some(Arc::new(Mutex::new(VtCustomVcpu::new(&vm_lk.shared_state, vpcb_hpa as *mut Vpcb)?)));
		Ok(())
	}

	fn delete_vcpu(&self, vm: CvmHandle, vcpu_id: u32) -> Result<(), Status>
	{
		match self.vm_list.read().get(vm.0 as usize)
		{
			Some(Some(vm)) => match vm.read().vcpus.write().get_mut(vcpu_id as usize)
			{
				Some(vcpu_opt) =>
				{
					*vcpu_opt = None;
					Ok(())
				}
				None => Err(Status::VCPU_NOT_EXIST),
			},
			_ => Err(Status::INVALID_PARAMETER),
		}
	}

	fn set_mapping(&self, vm: CvmHandle, info: &CvmMapping, hpa_list: &[u64]) -> Result<(), Status>
	{
		// EPT does not allow write-only mappings. Execute-only mappings are not supported either, as AMD-V does not.
		let flags = info.flags;
		if (flags.write() || flags.execute()) && !flags.read()
		{
			error!("Unsupported mapping permission: {flags:?}!");
			return Err(Status::INVALID_PARAMETER);
		}
		if page_mult(hpa_list.len()) != info.size as usize
		{
			error!("The mapping size (0x{:X}) does not equal to HPA-list length (0x{:X})!", hpa_list.len(), info.size);
			return Err(Status::INVALID_PARAMETER);
		}
		let vm_list_lk = self.vm_list.read();
		let Some(Some(vm)) = vm_list_lk.get(vm.0 as usize)
		else
		{
			error!("The VM Handle is invalid!");
			return Err(Status::INVALID_PARAMETER);
		};
		let vm_arc = vm.clone();
		let vm_lk = vm_arc.write();
		let shared_arc = vm_lk.shared_state.clone();
		let mut shared_lk = shared_arc.write();
		match shared_lk.get_eptm_mut(info.as_id)
		{
			Some(eptm) => eptm.set_mapping(info.base_gpa, hpa_list, info.flags),
			None => Err(Status::INVALID_PARAMETER),
		}
	}

	fn iopm(&self) -> u64
	{
		// I/O instructions in CVM guests are unconditionally intercepted.
		0
	}

	fn msrpm(&self) -> u64
	{
		self.cvm_msr_bitmap.phys
	}
}

impl VtHypervisor
{
	/// Returns the CVM vCPU specified by the handle and the vCPU ID.
	pub(super) fn get_cv_vcpu(&self, handle: u32, vcpu_id: u32) -> Result<Arc<Mutex<VtCustomVcpu>>, Status>
	{
		let vcpus = match self.vm_list.read().get(handle as usize)
		{
			Some(Some(vm)) => vm.read().vcpus.clone(),
			_ => return Err(Status::INVALID_PARAMETER),
		};
		match vcpus.read().get(vcpu_id as usize)
		{
			Some(Some(vcpu)) => Ok(vcpu.clone()),
			_ => Err(Status::VCPU_NOT_EXIST),
		}
	}
}

/// An EPT page table, along with the base of the guest-physical address range it translates.
struct VtCustomEptTable
{
	table: MemoryDescriptor<1, u64>,
	gpa_start: u64,
}

impl VtCustomEptTable
{
	fn new(gpa_start: u64) -> Option<Self>
	{
		let table: MemoryDescriptor<1, u64> = MemoryDescriptor::alloc()?;
		unsafe {
			memset(table.virt.cast(), 0, PAGE_SIZE);
		}
		Some(Self { table, gpa_start })
	}

	fn as_slice_mut(&mut self) -> &mut [u64]
	{
		unsafe { slice::from_raw_parts_mut(self.table.virt, PAGE_TABLE_ENTRIES64) }
	}

	/// Compares the range of this table with the guest-physical address, for binary searches.
	fn cmp_gpa(&self, gpa: u64, range: u64) -> CmpOrdering
	{
		if self.gpa_start > gpa
		{
			CmpOrdering::Greater
		}
		else if self.gpa_start + range <= gpa
		{
			CmpOrdering::Less
		}
		else
		{
			CmpOrdering::Equal
		}
	}
}

/// The EPT Manager of a CVM. It only maps 4KiB pages.
pub struct VtCustomEptManager
{
	pml4e: MemoryDescriptor<1, u64>,
	/// Page tables of each level, sorted by the base of guest-physical address.
	pdpte: Vec<VtCustomEptTable>,
	pde: Vec<VtCustomEptTable>,
	pte: Vec<VtCustomEptTable>,
}

/// Read, write and execute permission bits of EPT entries.
const EPT_RWX: u64 = 7;
/// Physical address mask of EPT entries.
const EPT_ADDRESS_MASK: u64 = 0x000F_FFFF_FFFF_F000;

impl VtCustomEptManager
{
	fn new() -> Option<Self>
	{
		let pml4e: MemoryDescriptor<1, u64> = MemoryDescriptor::alloc()?;
		unsafe {
			memset(pml4e.virt.cast(), 0, PAGE_SIZE);
		}
		Some(Self { pml4e, pdpte: Vec::new(), pde: Vec::new(), pte: Vec::new() })
	}

	/// Locates the page table translating the specified guest-physical address. The table is created if it does not exist. \
	/// Returns the index of the table in the list, and whether the table is newly created.
	fn locate_table(list: &mut Vec<VtCustomEptTable>, gpa: u64, range: u64) -> Result<(usize, bool), Status>
	{
		match list.binary_search_by(|t| t.cmp_gpa(gpa, range))
		{
			Ok(i) => Ok((i, false)),
			Err(i) =>
			{
				let Some(table) = VtCustomEptTable::new(gpa & !(range - 1))
				else
				{
					return Err(Status::INSUFFICIENT_RESOURCES);
				};
				list.try_reserve(1)?;
				list.insert(i, table);
				Ok((i, true))
			}
		}
	}

	fn set_pte_map(&mut self, gpa: u64, hpa: u64, flags: CvmMappingFlags) -> Result<(), Status>
	{
		// Make sure the paging structures exist, from the highest level to the lowest level.
		let (pdpt_i, pdpt_new) = Self::locate_table(&mut self.pdpte, gpa, PAGE_512GB_SIZE as u64)?;
		if pdpt_new
		{
			let pml4 = unsafe { slice::from_raw_parts_mut(self.pml4e.virt, PAGE_TABLE_ENTRIES64) };
			pml4[page_entry_index(page_512gb_count(gpa) as usize)] = self.pdpte[pdpt_i].table.phys | EPT_RWX;
		}
		let (pd_i, pd_new) = Self::locate_table(&mut self.pde, gpa, PAGE_1GB_SIZE as u64)?;
		if pd_new
		{
			let pd_phys = self.pde[pd_i].table.phys;
			self.pdpte[pdpt_i].as_slice_mut()[page_entry_index(page_1gb_count(gpa) as usize)] = pd_phys | EPT_RWX;
		}
		let (pt_i, pt_new) = Self::locate_table(&mut self.pte, gpa, PAGE_2MB_SIZE as u64)?;
		if pt_new
		{
			let pt_phys = self.pte[pt_i].table.phys;
			self.pde[pd_i].as_slice_mut()[page_entry_index(page_2mb_count(gpa) as usize)] = pt_phys | EPT_RWX;
		}
		let pte = if flags.read()
		{
			EptPte::construct(flags.read(), flags.write(), flags.execute(), MEMORY_TYPE_WB as u64, hpa).into_bits()
		}
		else
		{
			0
		};
		self.pte[pt_i].as_slice_mut()[page_entry_index(page_4kb_count(gpa) as usize)] = pte;
		Ok(())
	}

	fn set_mapping(&mut self, gpa: u64, hpa: &[u64], flags: CvmMappingFlags) -> Result<(), Status>
	{
		for (i, &pa) in hpa.iter().enumerate()
		{
			trace!("Mapping page {i} for GPA-Base: 0x{gpa:X}, HPA=0x{pa:X}");
			self.set_pte_map(gpa + page_4kb_mult(i as u64), pa, flags)?;
		}
		Ok(())
	}

	/// Translates the guest-physical address into host-physical address, along with writability and executability.
	pub(super) fn translate(&self, gpa: u64) -> Option<(u64, bool, bool)>
	{
		let mut table = self.pml4e.phys;
		let mut writable = true;
		let mut executable = true;
		for level in (0..4u8).rev()
		{
			let index = page_index_from_level(gpa, level) as usize;
			let entry = unsafe { (table as *const u64).add(index).read_volatile() };
			if entry & EPT_RWX == 0
			{
				return None;
			}
			writable &= entry & 2 != 0;
			executable &= entry & 4 != 0;
			table = entry & EPT_ADDRESS_MASK;
		}
		Some((table + page_offset_from_level(gpa, 0), writable, executable))
	}
}
