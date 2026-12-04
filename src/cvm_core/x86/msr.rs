/*
 * NoirVisor Core in Rust
 *
 * Copyright (c) Zero Tang, 2018-2026. All rights reserved.
 *
 * This file handles rdmsr/wrmsr instructions for NoirVisor Guests.
 *
 * This program is distributed in the hope that it will be useful, but
 * without any warranty (no matter implied warranty or merchantability
 * or fitness for a particular purpose, etc.).
 */

use core::cmp::Ordering;

use log::warn;
use static_collections::bitmap::RefBitmap;

use crate::{
	disasm::emulator::EmulatorOps,
	drv_core::lapic::{lapic_is_x2apic_mode, lapic_write_base},
	mshv_core::{MshvVcpuContext, msr::*},
	svm_core::amd64::msr::*,
	vt_core::ia32::msr::{MSR_BIOS_UPDATE_TRIGGER, MSR_MISC_ENABLE},
	xpf_core::{
		asm::msr::{rdmsr, wrmsr},
		hv_host::x86::ipi::{IpiVcpu, filter_icr},
		x86::msr::*,
	},
};

// Define the per-MSR handler methods of `MsrHandlerOps` trait.
// By default, the MSR is not virtualized, so that accessing it throws `#GP(0)`.
macro_rules! define_msr_handlers {
	($($(#[$attr:meta])* $name:ident => $index:expr;)*) => {
		$(
			$(#[$attr])*
			///
			/// See the `MsrHandler` type for the semantics of `write`, `value` and the return value.
			fn $name(&mut self, write: bool, _value: &mut u64) -> bool
			{
				not_virtualized($index, write)
			}
		)*
	};
}

/// ## `MsrHandlerOps` trait
/// The vCPU operations required by the shared MSR handlers.
///
/// Every method has a default implementation that does not virtualize the MSR, so that accessing it throws `#GP(0)`. \
/// A vCPU overrides the methods only for MSRs it intercepts.
pub trait MsrHandlerOps: EmulatorOps
{
	/// ## `mshv_context` method
	/// Returns the Microsoft TLFS context of the vCPU. \
	/// Return `None` if TLFS synthetic MSRs are not presented to this vCPU.
	fn mshv_context(&mut self) -> Option<&mut MshvVcpuContext>
	{
		None
	}

	/// ## `host_ipi` method
	/// Returns the IPI context if the guest of this vCPU owns the physical Local APIC (i.e.: it's the subverted host). \
	/// Return `None` if the Local APIC is not passed-thru to this vCPU (e.g.: CVM guests).
	fn host_ipi(&self) -> Option<&dyn IpiVcpu>
	{
		None
	}

	define_msr_handlers! {
		/// ## `handle_bios_trig` method
		/// Handles `IA32_BIOS_UPDT_TRIG` MSR, which triggers the microcode update.
		handle_bios_trig => MSR_BIOS_UPDATE_TRIGGER;
		/// ## `handle_sysenter_cs` method
		/// Handles `IA32_SYSENTER_CS` MSR.
		handle_sysenter_cs => MSR_SYSENTER_CS;
		/// ## `handle_sysenter_esp` method
		/// Handles `IA32_SYSENTER_ESP` MSR.
		handle_sysenter_esp => MSR_SYSENTER_ESP;
		/// ## `handle_sysenter_eip` method
		/// Handles `IA32_SYSENTER_EIP` MSR.
		handle_sysenter_eip => MSR_SYSENTER_EIP;
		/// ## `handle_misc_enable` method
		/// Handles Intel `IA32_MISC_ENABLE` MSR.
		handle_misc_enable => MSR_MISC_ENABLE;
		/// ## `handle_pat` method
		/// Handles `IA32_PAT` MSR.
		handle_pat => MSR_PAT;
		/// ## `handle_efer` method
		/// Handles `IA32_EFER` MSR.
		handle_efer => MSR_EFER;
		/// ## `handle_star` method
		/// Handles `STAR` MSR.
		handle_star => MSR_STAR;
		/// ## `handle_lstar` method
		/// Handles `LSTAR` MSR.
		handle_lstar => MSR_LSTAR;
		/// ## `handle_cstar` method
		/// Handles `CSTAR` MSR.
		handle_cstar => MSR_CSTAR;
		/// ## `handle_sfmask` method
		/// Handles `SFMASK` MSR.
		handle_sfmask => MSR_SFMASK;
		/// ## `handle_kgsbase` method
		/// Handles `KernelGSBase` MSR.
		handle_kgsbase => MSR_KERNEL_GS_BASE;
		/// ## `handle_hwcr` method
		/// Handles AMD `HWCR` MSR.
		handle_hwcr => MSR_HWCR;
		/// ## `handle_tsc_ratio` method
		/// Handles AMD-V `TSC_RATIO` MSR.
		handle_tsc_ratio => MSR_TSC_RATIO;
		/// ## `handle_vm_cr` method
		/// Handles AMD-V `VM_CR` MSR.
		handle_vm_cr => MSR_VMCR;
		/// ## `handle_ignne` method
		/// Handles AMD-V `IGNNE` MSR.
		handle_ignne => MSR_IGNNE;
		/// ## `handle_smm_ctl` method
		/// Handles AMD-V `SMM_CTL` MSR.
		handle_smm_ctl => MSR_SMM_CTRL;
		/// ## `handle_hsave_pa` method
		/// Handles AMD-V `VM_HSAVE_PA` MSR.
		handle_hsave_pa => MSR_HSAVE_PA;
		/// ## `handle_svm_key` method
		/// Handles AMD-V `SVM_KEY` MSR.
		handle_svm_key => MSR_SVM_KEY;
	}
}

/// ## `MsrHandler` type
/// Shared handler of an MSR.
/// The vCPU is `'static` so that methods of `MsrHandlerOps` (e.g.: `<dyn MsrHandlerOps>::handle_efer`) can be handlers.
///
/// The `write` indicates whether the VM-Exit is induced by `wrmsr` or `rdmsr` instruction. \
/// The `value` references the value of the MSR.
/// - If `write` is false, the handler should write the result of `rdmsr` into `value`.
/// - If `write` is true, `value` is referencing the content to be written into the specified MSR.
///
/// The return value indicates if this MSR-access is successful or not.
/// - If successful, advance the rip and resume the guest.
/// - If failed, inject `#GP(0)` exception and resume the guest.
pub type MsrHandler = fn(vcpu: &mut (dyn MsrHandlerOps + 'static), write: bool, value: &mut u64) -> bool;

/// ## `not_virtualized` function
/// Logs an access to MSR `index` that is not virtualized on this vCPU. Always returns `false` in order to throw `#GP(0)`.
#[cold]
pub fn not_virtualized(index: u32, write: bool) -> bool
{
	let op = if write { "wrmsr" } else { "rdmsr" };
	warn!("{op} on MSR 0x{index:X} is not virtualized on this vCPU! Injecting #GP(0)...");
	false
}

fn handle_apic_base(vcpu: &mut (dyn MsrHandlerOps + 'static), write: bool, value: &mut u64) -> bool
{
	if vcpu.host_ipi().is_none()
	{
		not_virtualized(MSR_APIC_BASE, write)
	}
	else if write
	{
		// Track the mode of the Local APIC.
		lapic_write_base(*value)
	}
	else
	{
		*value = rdmsr(MSR_APIC_BASE);
		true
	}
}

fn handle_x2apic_icr(vcpu: &mut (dyn MsrHandlerOps + 'static), write: bool, value: &mut u64) -> bool
{
	let Some(ipi) = vcpu.host_ipi()
	else
	{
		return not_virtualized(MSR_X2APIC_ICR, write);
	};
	// Accessing ICR in non-x2APIC mode would cause #GP.
	if !lapic_is_x2apic_mode()
	{
		false
	}
	else if write
	{
		// Writing reserved bits would cause #GP.
		const ICR_RESERVED_BITS: u64 = 0xFFF33000;
		if *value & ICR_RESERVED_BITS != 0
		{
			return false;
		}
		// INIT and Startup-IPI must go through the filter.
		if !filter_icr(ipi.ipi_mailboxes(), ipi.ipi_index(), *value as u32, (*value >> 32) as u32)
		{
			wrmsr(MSR_X2APIC_ICR, *value);
		}
		true
	}
	else
	{
		*value = rdmsr(MSR_X2APIC_ICR);
		true
	}
}

// Forward the access of TLFS synthetic MSRs to the TLFS context.
macro_rules! tlfs_handler {
	($index:expr, $f:expr) => {
		|vcpu: &mut (dyn MsrHandlerOps + 'static), write: bool, value: &mut u64| match vcpu.mshv_context()
		{
			Some(ctxt) => $f(ctxt, write, value),
			None => not_virtualized($index, write),
		}
	};
}

/// ## `MsrHandlerGroup` structure
/// A group of handlers of MSRs with contiguous indices.
struct MsrHandlerGroup
{
	/// The MSR index of the first handler in this group.
	start: u32,
	group: &'static [MsrHandler],
}

impl MsrHandlerGroup
{
	/// ## `compare` method
	/// Compare this group against the MSR `index`. \
	/// Returns `Ordering::Equal` if `index` is covered by this group.
	fn compare(&self, index: u32) -> Ordering
	{
		if index < self.start
		{
			Ordering::Greater
		}
		else if (index - self.start) as usize >= self.group.len()
		{
			Ordering::Less
		}
		else
		{
			Ordering::Equal
		}
	}

	/// ## `end` method
	/// Returns the MSR index next to the last handler in this group.
	const fn end(&self) -> u64
	{
		self.start as u64 + self.group.len() as u64
	}
}

/// MSR handlers are scattered in groups. This 2D array is sorted by the starting MSR index of each group.
static MSR_HANDLER_GROUPS: [MsrHandlerGroup; 14] = [
	MsrHandlerGroup { start: MSR_APIC_BASE, group: &[handle_apic_base] },
	MsrHandlerGroup { start: MSR_BIOS_UPDATE_TRIGGER, group: &[<dyn MsrHandlerOps>::handle_bios_trig] },
	MsrHandlerGroup {
		start: MSR_SYSENTER_CS,
		group: &[
			<dyn MsrHandlerOps>::handle_sysenter_cs,
			<dyn MsrHandlerOps>::handle_sysenter_esp,
			<dyn MsrHandlerOps>::handle_sysenter_eip,
		],
	},
	MsrHandlerGroup { start: MSR_MISC_ENABLE, group: &[<dyn MsrHandlerOps>::handle_misc_enable] },
	MsrHandlerGroup { start: MSR_PAT, group: &[<dyn MsrHandlerOps>::handle_pat] },
	MsrHandlerGroup { start: MSR_X2APIC_ICR, group: &[handle_x2apic_icr] },
	MsrHandlerGroup {
		start: HV_X64_MSR_GUEST_OS_ID,
		group: &[
			tlfs_handler!(HV_X64_MSR_GUEST_OS_ID, MshvVcpuContext::handle_guest_os_id),
			tlfs_handler!(HV_X64_MSR_HYPERCALL, MshvVcpuContext::handle_hypercall),
			tlfs_handler!(HV_X64_MSR_VP_INDEX, MshvVcpuContext::handle_vp_index),
		],
	},
	MsrHandlerGroup {
		start: HV_X64_MSR_EOI,
		group: &[
			tlfs_handler!(HV_X64_MSR_EOI, MshvVcpuContext::handle_eoi),
			tlfs_handler!(HV_X64_MSR_ICR, MshvVcpuContext::handle_icr),
			tlfs_handler!(HV_X64_MSR_TPR, MshvVcpuContext::handle_tpr),
		],
	},
	MsrHandlerGroup {
		start: HV_X64_MSR_CRASH_P0,
		group: &[
			tlfs_handler!(HV_X64_MSR_CRASH_P0, MshvVcpuContext::handle_crash_param::<0>),
			tlfs_handler!(HV_X64_MSR_CRASH_P1, MshvVcpuContext::handle_crash_param::<1>),
			tlfs_handler!(HV_X64_MSR_CRASH_P2, MshvVcpuContext::handle_crash_param::<2>),
			tlfs_handler!(HV_X64_MSR_CRASH_P3, MshvVcpuContext::handle_crash_param::<3>),
			tlfs_handler!(HV_X64_MSR_CRASH_P4, MshvVcpuContext::handle_crash_param::<4>),
			tlfs_handler!(HV_X64_MSR_CRASH_CTL, MshvVcpuContext::handle_crash_ctl),
		],
	},
	MsrHandlerGroup {
		start: MSR_EFER,
		group: &[
			<dyn MsrHandlerOps>::handle_efer,
			<dyn MsrHandlerOps>::handle_star,
			<dyn MsrHandlerOps>::handle_lstar,
			<dyn MsrHandlerOps>::handle_cstar,
			<dyn MsrHandlerOps>::handle_sfmask,
		],
	},
	MsrHandlerGroup { start: MSR_KERNEL_GS_BASE, group: &[<dyn MsrHandlerOps>::handle_kgsbase] },
	MsrHandlerGroup { start: MSR_HWCR, group: &[<dyn MsrHandlerOps>::handle_hwcr] },
	MsrHandlerGroup { start: MSR_TSC_RATIO, group: &[<dyn MsrHandlerOps>::handle_tsc_ratio] },
	MsrHandlerGroup {
		start: MSR_VMCR,
		group: &[
			<dyn MsrHandlerOps>::handle_vm_cr,
			<dyn MsrHandlerOps>::handle_ignne,
			<dyn MsrHandlerOps>::handle_smm_ctl,
			<dyn MsrHandlerOps>::handle_hsave_pa,
			<dyn MsrHandlerOps>::handle_svm_key,
		],
	},
];

/// ## `is_sorted` function
/// Checks if the groups are sorted in ascending order without overlapping.
const fn is_sorted(groups: &[MsrHandlerGroup]) -> bool
{
	let mut i = 1;
	while i < groups.len()
	{
		if groups[i - 1].end() > groups[i].start as u64
		{
			return false;
		}
		i += 1;
	}
	true
}

// Binary-search requires the groups to be sorted. Verify it at compile time.
const _: () = assert!(is_sorted(&MSR_HANDLER_GROUPS), "MSR handler groups must be sorted without overlapping!");

/// ## `dispatch_msr_handler` function
/// Look for the handler of MSR `index`. Returns `None` if this MSR is not virtualized by NoirVisor.
pub fn dispatch_msr_handler(index: u32) -> Option<MsrHandler>
{
	// It is virtually impossible to dispatch the MSR handler in O(1) time in that they're very scattered.
	// However, even though the distribution is scattered, MSRs usually appear in groups.
	// As such, binary-search the group first, then index the handler in the group in O(1) time.
	// The time complexity is O(log G), where G is the number of groups, rather than the number of handlers.
	let i = MSR_HANDLER_GROUPS.binary_search_by(|g| g.compare(index)).ok()?;
	let g = &MSR_HANDLER_GROUPS[i];
	g.group.get((index - g.start) as usize).copied()
}

/// ## `handle_msr` function
/// Handles an `rdmsr` (if `write` is false) or `wrmsr` (if `write` is true) instruction on MSR `index`. \
/// See the `MsrHandler` type for the semantics of `value` and the return value.
pub fn handle_msr(vcpu: &mut (dyn MsrHandlerOps + 'static), index: u32, write: bool, value: &mut u64) -> bool
{
	match dispatch_msr_handler(index)
	{
		Some(handler) => handler(vcpu, write, value),
		None =>
		{
			let op = if write { "wrmsr" } else { "rdmsr" };
			warn!("Unexpected {op} is intercepted! Index=0x{index:X}. Injecting #GP(0)...");
			false
		}
	}
}

/// ## `MsrPassThrough` structure
/// A range of MSRs (`first` to `last`, inclusive) whose reads and/or writes are not intercepted. \
/// Both AMD-V and Intel VT-x intercept every MSR access of the subverted host, except the ones in a whitelist of this structure.
pub struct MsrPassThrough
{
	first: u32,
	last: u32,
	read: bool,
	write: bool,
}

/// Pass through both reads and writes of MSRs from `first` to `last`.
pub const fn both(first: u32, last: u32) -> MsrPassThrough
{
	MsrPassThrough { first, last, read: true, write: true }
}

/// Pass through reads of MSRs from `first` to `last`. Writes are intercepted.
pub const fn read(first: u32, last: u32) -> MsrPassThrough
{
	MsrPassThrough { first, last, read: true, write: false }
}

/// ## `passes_through` function
/// Checks if reads (if `write` is false) or writes (if `write` is true) of MSR `index` are whitelisted.
pub const fn passes_through(whitelist: &[MsrPassThrough], index: u32, write: bool) -> bool
{
	let mut i = 0;
	while i < whitelist.len()
	{
		let e = &whitelist[i];
		if index >= e.first && index <= e.last && if write { e.write } else { e.read }
		{
			return true;
		}
		i += 1;
	}
	false
}

/// ## `intercepted_by_design` function
/// Checks that none of the MSRs in `both` is whitelisted, and that writes to none of the MSRs in `write` are whitelisted. \
/// Use this function to verify at compile time that the MSRs virtualized by NoirVisor are not whitelisted by mistake.
pub const fn intercepted_by_design(whitelist: &[MsrPassThrough], both: &[u32], write: &[u32]) -> bool
{
	let mut i = 0;
	while i < both.len()
	{
		if passes_through(whitelist, both[i], false) || passes_through(whitelist, both[i], true)
		{
			return false;
		}
		i += 1;
	}
	i = 0;
	while i < write.len()
	{
		if passes_through(whitelist, write[i], true)
		{
			return false;
		}
		i += 1;
	}
	true
}

/// ## `apply_msr_whitelist` function
/// Clears the interception bits of whitelisted MSRs in the MSR bitmap. \
/// `bit_of` locates the interception bit of reads (if `write` is false) or writes (if `write` is true) of an MSR.
/// It returns `None` if the MSR is not covered by the MSR bitmap. \
/// The MSR bitmap must have been filled with ones (i.e.: intercept everything) before calling this function.
pub fn apply_msr_whitelist<const N: usize>(
	whitelist: &[MsrPassThrough],
	bitmap: &mut RefBitmap<N>,
	bit_of: impl Fn(u32, bool) -> Option<u32>,
)
{
	for e in whitelist
	{
		for index in e.first..=e.last
		{
			for (write, pass) in [(false, e.read), (true, e.write)]
			{
				if !pass
				{
					continue;
				}
				match bit_of(index, write)
				{
					Some(bit) =>
					{
						let _ = bitmap.assign(bit as usize, false);
					}
					None => warn!("MSR 0x{index:X} is not covered by the MSR bitmap!"),
				}
			}
		}
	}
}
