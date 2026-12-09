/*
 * NoirVisor Core in Rust
 *
 * Copyright (c) Zero Tang, 2018-2026. All rights reserved.
 *
 * This file handles Hypercalls in Intel VT-x of NoirVisor Core in Rust.
 *
 * This program is distributed in the hope that it will be useful, but
 * without any warranty (no matter implied warranty or merchantability
 * or fitness for a particular purpose, etc.).
 */

use core::{
	alloc::Layout,
	ffi::c_void,
	mem::{MaybeUninit, offset_of},
	slice,
};

use log::{error, info, warn};
use nvcvm::{
	hvcall::*,
	interface::{CVM_CAPABILITY_CODE_FEATURES, CvmCapabilityFeatures, CvmHandle, CvmMapping, InterceptCode},
	status::{Status, unwrap_status},
};
use pastey::paste;

use super::{VtHypervisor, VtVcpu, custom::VtCustomVcpu};
use crate::{
	cvm_core::x86::*,
	disasm::emulator::EmulatorOps,
	xpf_core::{
		asm::crdr::write_cr2,
		nvbdk::page_4kb_mult,
		x86::interrupts::{INVALID_OPCODE_FAULT, PAGE_FAULT},
	},
};

type HypercallResult = Result<Status, (u8, Option<u32>)>;

macro_rules! check_context_size {
	($name:tt,$size:expr) => {
		paste! {
			if $size<size_of::<[<CvmHypercall $name Context>]>()
			{
				return Ok(Status::BUFFER_TOO_SMALL);
			}
		}
	};
}

impl VtVcpu
{
	/// Reads the hypercall context from the guest's virtual memory. A page fault is thrown to the guest on failure.
	fn read_hvcall_context<T>(&mut self, va: u64) -> Result<T, (u8, Option<u32>)>
	{
		let mut buff: MaybeUninit<T> = MaybeUninit::uninit();
		match self.read_virt(va, unsafe { slice::from_raw_parts_mut(buff.as_mut_ptr().cast(), size_of::<T>()) })
		{
			Ok(_) => Ok(unsafe { buff.assume_init() }),
			Err((code, fault_va)) =>
			{
				error!("Page-Fault while reading from CVM-Hypercall Context! CR2: 0x{fault_va:X}, Code: {code}");
				// Intel VT-x does not switch CR2. Load the faulting address before injecting #PF.
				write_cr2(fault_va);
				Err((PAGE_FAULT, Some(code.into_bits())))
			}
		}
	}

	/// Writes the hypercall context into the guest's virtual memory. A page fault is thrown to the guest on failure.
	fn write_hvcall_context(&mut self, va: u64, data: &[u8]) -> Result<(), (u8, Option<u32>)>
	{
		match self.write_virt(va, data)
		{
			Ok(_) => Ok(()),
			Err((code, fault_va)) =>
			{
				error!("Page-Fault while writing to CVM-Hypercall Context! CR2: 0x{fault_va:X}, Code: {code}");
				write_cr2(fault_va);
				Err((PAGE_FAULT, Some(code.into_bits())))
			}
		}
	}

	fn hvcall_unknown(&mut self, context: *mut c_void, _context_size: usize) -> HypercallResult
	{
		let code = self.get_gpr(1) as u32;
		warn!("Unknown Hypercall Code 0x{code:X} is called! Context={context:p}");
		Err((INVALID_OPCODE_FAULT, None))
	}

	fn hvcall_restore(&mut self, _context: *mut c_void, _context_size: usize) -> HypercallResult
	{
		// Since NoirVisor is strictly Type-I Hypervisor, this hypercall code is reserved now.
		Err((INVALID_OPCODE_FAULT, None))
	}

	fn hvcall_alloc_tlb_tag(&mut self, _context: *mut c_void, _context_size: usize) -> HypercallResult
	{
		Ok(Status::NOT_IMPLEMENTED)
	}

	fn hvcall_exit_boot_services(&mut self, _context: *mut c_void, _context_size: usize) -> HypercallResult
	{
		info!("ExitBootServices event is triggered! UEFI now enters Runtime Stage!");
		Ok(Status::SUCCESS)
	}

	fn hvcall_get_cap(&mut self, context: *mut c_void, context_size: usize) -> HypercallResult
	{
		check_context_size!(GetCapability, context_size);
		let code: u32 = self.read_hvcall_context((context as usize + offset_of!(CvmHypercallGetCapabilityContext, code)) as u64)?;
		match code
		{
			CVM_CAPABILITY_CODE_FEATURES =>
			{
				let cap = CvmCapabilityFeatures { rsvd: [0; 8] };
				let data = unsafe { slice::from_raw_parts((&raw const cap).cast(), size_of::<CvmCapabilityFeatures>()) };
				self.write_hvcall_context((context as usize + offset_of!(CvmHypercallGetCapabilityContext, raw)) as u64, data)?;
				Ok(Status::SUCCESS)
			}
			code =>
			{
				error!("Get-Capability is not supported for code 0x{code:X}!");
				Ok(Status::NOT_IMPLEMENTED)
			}
		}
	}

	fn hvcall_create_vm(&mut self, context: *mut c_void, context_size: usize) -> HypercallResult
	{
		check_context_size!(CreateVm, context_size);
		match create_vm()
		{
			Ok(vm) =>
			{
				self.write_hvcall_context(context as u64, &vm.0.to_ne_bytes())?;
				Ok(Status::SUCCESS)
			}
			Err(st) => Ok(st),
		}
	}

	fn hvcall_delete_vm(&mut self, context: *mut c_void, context_size: usize) -> HypercallResult
	{
		check_context_size!(DeleteVm, context_size);
		let handle: u32 = self.read_hvcall_context(context as u64)?;
		Ok(unwrap_status(delete_vm(CvmHandle(handle))))
	}

	fn hvcall_create_vcpu(&mut self, context: *mut c_void, context_size: usize) -> HypercallResult
	{
		check_context_size!(CreateVcpu, context_size);
		let ctxt: CvmHypercallCreateVcpuContext = self.read_hvcall_context(context as u64)?;
		Ok(unwrap_status(create_vcpu(CvmHandle(ctxt.handle), ctxt.vcpu_id, ctxt.vpcb_hpa)))
	}

	fn hvcall_delete_vcpu(&mut self, context: *mut c_void, context_size: usize) -> HypercallResult
	{
		check_context_size!(DeleteVcpu, context_size);
		let ctxt: CvmHypercallDeleteVcpuContext = self.read_hvcall_context(context as u64)?;
		Ok(unwrap_status(delete_vcpu(CvmHandle(ctxt.handle), ctxt.vcpu_id)))
	}

	fn hvcall_set_mapping(&mut self, context: *mut c_void, context_size: usize) -> HypercallResult
	{
		check_context_size!(SetMapping, context_size);
		let ctxt: CvmHypercallSetMappingContext = self.read_hvcall_context(context as u64)?;
		let pages = ctxt.pages as usize;
		if pages == 0
		{
			return Ok(Status::INVALID_PARAMETER);
		}
		let header_size = size_of::<CvmHypercallSetMappingContext>();
		let hpa_list_size = pages << 3;
		if context_size - header_size < hpa_list_size
		{
			error!("Context is too small to contain HPA List!");
			return Ok(Status::BUFFER_TOO_SMALL);
		}
		unsafe {
			let layout = Layout::from_size_align_unchecked(hpa_list_size, align_of::<u64>());
			let hpa_list_buff = alloc::alloc::alloc(layout);
			if hpa_list_buff.is_null()
			{
				return Ok(Status::INSUFFICIENT_RESOURCES);
			}
			let r = match self.read_virt(context as u64 + header_size as u64, slice::from_raw_parts_mut(hpa_list_buff, hpa_list_size))
			{
				Ok(_) =>
				{
					let hpa_list: &[u64] = slice::from_raw_parts(hpa_list_buff.cast(), pages);
					let mapping =
						CvmMapping { base_gpa: ctxt.gpa, size: page_4kb_mult(pages as u64), as_id: ctxt.as_id, flags: ctxt.flags };
					Ok(unwrap_status(set_mapping(CvmHandle(ctxt.handle), &mapping, hpa_list)))
				}
				Err((code, fault_va)) =>
				{
					error!("Page-Fault while reading from CVM-Hypercall Context! CR2: 0x{fault_va:X}, Code: {code}");
					write_cr2(fault_va);
					Err((PAGE_FAULT, Some(code.into_bits())))
				}
			};
			alloc::alloc::dealloc(hpa_list_buff, layout);
			r
		}
	}

	fn hvcall_run_vcpu(&mut self, context: *mut c_void, context_size: usize) -> HypercallResult
	{
		check_context_size!(RunVcpu, context_size);
		let ctxt: CvmHypercallRunVcpuContext = self.read_hvcall_context(context as u64)?;
		let hv: &VtHypervisor = unsafe { &*self.hypervisor.cast() };
		let vcpu = match hv.get_cv_vcpu(ctxt.handle, ctxt.vcpu_id)
		{
			Ok(vcpu) => vcpu,
			Err(Status::VCPU_NOT_EXIST) => return Ok(Status::SYNCHRONIZATION_VIOLATION),
			Err(st) => return Ok(st),
		};
		let Some(mut vcpu_lk) = vcpu.try_lock()
		else
		{
			error!("Failed to acquire vCPU mutex!");
			return Ok(Status::SYNCHRONIZATION_VIOLATION);
		};
		if vcpu_lk.take_rescission()
		{
			// The user hypervisor rescinded the vCPU before it runs. Do not enter the guest at all.
			vcpu_lk.vpcb_mut().intercept_code = InterceptCode::RESCISSION;
			return Ok(Status::SUCCESS);
		}
		// Save the VM-Handle and vCPU ID.
		self.cv_host_save.from_vcpu = Some((CvmHandle(ctxt.handle), ctxt.vcpu_id));
		// Complete the hypercall for the subverted host before the VMCS is switched.
		self.get_stack_top_mut().gpr_state.rax = Status::SUCCESS.0 as u64;
		self.advance_rip();
		self.cached_ctxt.flush();
		// We need to circumvent the RAII in order to keep the vCPU's mutex locked.
		self.switch_world_to_guest(spin::MutexGuard::leak(vcpu_lk));
		Ok(Status::SUCCESS)
	}

	/// Locks the specified CVM vCPU (which must not be running) and performs an operation on it.
	fn with_cv_vcpu(&self, handle: u32, vcpu_id: u32, f: impl FnOnce(&mut VtCustomVcpu) -> Result<(), Status>) -> Status
	{
		let hv: &VtHypervisor = unsafe { &*self.hypervisor.cast() };
		let vcpu = match hv.get_cv_vcpu(handle, vcpu_id)
		{
			Ok(vcpu) => vcpu,
			Err(st) => return st,
		};
		// If the vCPU is running, the operation must be rejected.
		let Some(mut vcpu_lk) = vcpu.try_lock()
		else
		{
			return Status::SYNCHRONIZATION_VIOLATION;
		};
		unwrap_status(f(&mut vcpu_lk))
	}

	fn hvcall_request_event(&mut self, context: *mut c_void, context_size: usize) -> HypercallResult
	{
		check_context_size!(RequestEvent, context_size);
		let ctxt: CvmHypercallRequestEventContext = self.read_hvcall_context(context as u64)?;
		Ok(self.with_cv_vcpu(ctxt.handle, ctxt.vcpu_id, |cvcpu| cvcpu.request_event(&ctxt.event)))
	}

	fn hvcall_set_vcpu_option(&mut self, context: *mut c_void, context_size: usize) -> HypercallResult
	{
		check_context_size!(SetVcpuOption, context_size);
		let ctxt: CvmHypercallSetVcpuOptionContext = self.read_hvcall_context(context as u64)?;
		Ok(self.with_cv_vcpu(ctxt.handle, ctxt.vcpu_id, |cvcpu| cvcpu.set_option(ctxt.option, ctxt.value)))
	}
}

pub(super) type VtHypercallHandler = fn(&mut VtVcpu, context: *mut c_void, context_size: usize) -> HypercallResult;

static VT_HYPERCALL_HANDLER_BASE: [VtHypercallHandler; 4] =
	[VtVcpu::hvcall_unknown, VtVcpu::hvcall_restore, VtVcpu::hvcall_alloc_tlb_tag, VtVcpu::hvcall_exit_boot_services];

static VT_HYPERCALL_HANDLER_CVM: [VtHypercallHandler; 0x30] = {
	let mut x: [VtHypercallHandler; 0x30] = [VtVcpu::hvcall_unknown; 0x30];
	const fn set(array: &mut [VtHypercallHandler], code: u32, handler: VtHypercallHandler)
	{
		array[(code as usize) & 0xFFFF] = handler;
	}
	set(&mut x, CVM_HYPERCALL_GET_CAPABILITY, VtVcpu::hvcall_get_cap);
	set(&mut x, CVM_HYPERCALL_CREATE_VM, VtVcpu::hvcall_create_vm);
	set(&mut x, CVM_HYPERCALL_DELETE_VM, VtVcpu::hvcall_delete_vm);
	set(&mut x, CVM_HYPERCALL_CREATE_VCPU, VtVcpu::hvcall_create_vcpu);
	set(&mut x, CVM_HYPERCALL_DELETE_VCPU, VtVcpu::hvcall_delete_vcpu);
	set(&mut x, CVM_HYPERCALL_SET_MAPPING, VtVcpu::hvcall_set_mapping);
	set(&mut x, CVM_HYPERCALL_RUN_VCPU, VtVcpu::hvcall_run_vcpu);
	set(&mut x, CVM_HYPERCALL_REQUEST_EVENT, VtVcpu::hvcall_request_event);
	set(&mut x, CVM_HYPERCALL_SET_VCPU_OPTION, VtVcpu::hvcall_set_vcpu_option);
	x
};

static VT_HYPERCALL_HANDLER_GROUPS: [&[VtHypercallHandler]; 2] = [&VT_HYPERCALL_HANDLER_BASE, &VT_HYPERCALL_HANDLER_CVM];

#[inline]
pub(super) fn dispatch_hypercall(code: u32) -> VtHypercallHandler
{
	let group = (code >> 16) as usize;
	match VT_HYPERCALL_HANDLER_GROUPS.get(group)
	{
		Some(&g) =>
		{
			let index = (code & 0xffff) as usize;
			match g.get(index)
			{
				Some(&h) => h,
				None => VtVcpu::hvcall_unknown,
			}
		}
		None => VtVcpu::hvcall_unknown,
	}
}
