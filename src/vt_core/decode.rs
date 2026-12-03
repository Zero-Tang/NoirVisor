/*
 * NoirVisor Core in Rust
 *
 * Copyright (c) Zero Tang, 2018-2026. All rights reserved.
 *
 * This file helps fetching and decoding instructions in Intel VT-x of
 * NoirVisor Core in Rust since it's not supported in the processor.
 *
 * This program is distributed in the hope that it will be useful, but
 * without any warranty (no matter implied warranty or merchantability
 * or fitness for a particular purpose, etc.).
 */

use core::{
	ffi::c_void,
	slice,
	sync::atomic::{AtomicU64, Ordering},
};

use crate::{
	cvm_core::x86::{
		cpuid::{CpuidHandlerOps, StaticCpuidData},
		msr::MsrHandlerOps,
	},
	disasm::emulator::EmulatorOps,
	mshv_core::MshvVcpuContext,
	vt_core::{VtHypervisor, VtVcpu, vmcs::*},
	xpf_core::{
		asm::vt::{vmread16, vmread32, vmread64, vmreadptr, vmwrite16},
		hv_host::x86::ipi::IpiVcpu,
		x86::{
			crdr::{Cr0, Cr4, Xcr0},
			msr::Efer,
		},
	},
};

impl EmulatorOps for VtVcpu
{
	fn get_gpr(&self, gpr_index: usize) -> u64
	{
		self.get_stack_top().gpr_state.read(gpr_index).unwrap()
	}

	fn set_gpr(&mut self, gpr_index: usize, value: u64)
	{
		self.get_stack_top_mut().gpr_state.write(gpr_index, value);
	}

	fn get_rip(&self) -> u64
	{
		self.cached_ctxt.rip
	}

	fn get_seg_selector(&self, seg_index: usize) -> u16
	{
		vmread16(GUEST_ES_SELECTOR + (seg_index << 1)).unwrap()
	}

	fn set_seg_selector(&mut self, seg_index: usize, value: u16)
	{
		vmwrite16(GUEST_ES_SELECTOR + (seg_index << 1), value);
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
		Xcr0::from_bits(self.get_stack_top().guest_xcr0)
	}

	fn is_user_mode(&self) -> bool
	{
		let ss_ar = SegmentAccessRights::from_bits(vmread32(GUEST_SS_ACCESS_RIGHTS).unwrap());
		ss_ar.dpl() == 3
	}

	fn read_gpa(&mut self, gpa: u64, value: &mut [u8]) -> usize
	{
		let hv: &mut VtHypervisor = unsafe { &mut *self.hypervisor.cast() };
		if hv.mmio_space.dispatch_input(gpa, value, self as *mut Self as *mut c_void).is_err()
		{
			// Cannot dispatch MMIO input handler. Then simply pass-thru to system memory.
			let src = unsafe { slice::from_raw_parts(gpa as *const u8, value.len()) };
			value.copy_from_slice(src);
		}
		value.len()
	}

	fn write_gpa(&mut self, gpa: u64, value: &[u8]) -> usize
	{
		let hv: &mut VtHypervisor = unsafe { &mut *self.hypervisor.cast() };
		if hv.mmio_space.dispatch_output(gpa, value, self as *mut Self as *mut c_void).is_err()
		{
			// Cannot dispatch MMIO output handler. Then simply pass-thru to system memory.
			let dest = unsafe { slice::from_raw_parts_mut(gpa as *mut u8, value.len()) };
			dest.copy_from_slice(value);
		}
		value.len()
	}

	fn set_gpa_bits64(&mut self, gpa: u64, bits: u64, ordering: Ordering) -> u64
	{
		// The subverted host's system memory is identity-mapped.
		unsafe { AtomicU64::from_ptr(gpa as *mut u64) }.fetch_or(bits, ordering)
	}
}

impl VtVcpu
{
	pub(super) fn get_current_bitness(&self) -> u32
	{
		let cs_ar = SegmentAccessRights::from_bits(vmread32(GUEST_CS_ACCESS_RIGHTS).unwrap());
		let efer = self.get_efer();
		if efer.lma()
		{
			// Long-Mode is active. It could be either 32-bit or 64-bit.
			if cs_ar.long_mode() { 64 } else { 32 }
		}
		else
		{
			// Long-Mode is inactive. It could be either 16-bit or 32-bit.
			if cs_ar.default_size() { 32 } else { 16 }
		}
	}

	pub(super) fn fetch_instruction(&mut self) -> [u8; 15]
	{
		let mut instruction_bytes: [u8; 15] = [0; 15];
		let rip = vmread64(GUEST_RIP).unwrap();
		if let Err((e, _)) = self.read_virt(rip, &mut instruction_bytes)
		{
			panic!("Page-fault is triggered by software while fetching instruction! Code: 0x{:08X}, rip=0x{rip:016X}", e.into_bits());
		}
		instruction_bytes
	}
}

impl CpuidHandlerOps for VtVcpu
{
	fn static_cpuid_data(&self) -> &StaticCpuidData
	{
		&self.static_cpuid
	}
}

impl MsrHandlerOps for VtVcpu
{
	fn mshv_context(&mut self) -> Option<&mut MshvVcpuContext>
	{
		Some(&mut self.mshv_ctxt)
	}

	fn host_ipi(&self) -> Option<&dyn IpiVcpu>
	{
		Some(self)
	}

	fn handle_bios_trig(&mut self, write: bool, value: &mut u64) -> bool
	{
		// Prevent the Guest from updating microcode.
		if !write
		{
			// Returning u64::MAX should prevent the guest from loading microcodes,
			// unless they ignore the current version of microcode.
			*value = u64::MAX;
		}
		// Writes are simply ignored.
		true
	}
}
