/*
 * NoirVisor Core in Rust
 *
 * Copyright (c) Zero Tang, 2018-2026. All rights reserved.
 *
 * This file defines the MSR-Bitmap of the subverted host for Intel VT-x.
 *
 * This program is distributed in the hope that it will be useful, but
 * without any warranty (no matter implied warranty or merchantability
 * or fitness for a particular purpose, etc.).
 */

use static_collections::bitmap::RefBitmap;

use super::ia32::msr::*;
use crate::{
	cvm_core::x86::msr::{MsrPassThrough, both, intercepted_by_design, read},
	xpf_core::x86::msr::*,
};

/// ## MSR Whitelist
/// The MSR-Bitmap of the subverted host intercepts every MSR access, except the ones listed here. \
/// An intercepted MSR access that the shared MSR handlers don't virtualize throws `#GP(0)` into the guest.
///
/// NoirVisor passes the MCE/MCA features of `cpuid` through, so every machine-check MSR covered by the MSR-Bitmap
/// is passed through as well.
///
/// MSRs outside the ranges covered by the MSR-Bitmap are always intercepted, regardless of this list.
///
/// Notable MSRs left intercepted (thus `#GP(0)`):
/// - VMX capability MSRs, because NoirVisor hides VMX in `cpuid`.
/// - `MISC_FEATURE_ENABLES`, so that the guest can't enable CPUID-faulting.
/// - PEBS MSRs and `DS_AREA`. PEBS persists across VMX transitions, so PEBS records would be written
///   into the guest's DS save area (linear addresses) while the host is running, translated by the host's paging.
static VT_MSR_WHITELIST: &[MsrPassThrough] = &[
	// Legacy machine-check address and type MSRs.
	both(MSR_MC_ADDR, MSR_MC_TYPE),
	both(MSR_TSC, MSR_TSC),
	read(MSR_PLATFORM_ID, MSR_PLATFORM_ID),
	// Writes to the APIC Base are intercepted in order to track the mode of the Local APIC.
	read(MSR_APIC_BASE, MSR_APIC_BASE),
	read(MSR_SMI_COUNT, MSR_SMI_COUNT),
	// Writes to the Feature Control are intercepted in order to prevent the guest from changing VMX enablement.
	read(MSR_FEATURE_CONTROL, MSR_FEATURE_CONTROL),
	both(MSR_TSC_ADJUST, MSR_TSC_ADJUST),
	both(MSR_SPEC_CTRL, MSR_PRED_CMD),
	read(MSR_PPIN_CTL, MSR_PPIN),
	// Accesses to the microcode update trigger are intercepted. Reading the microcode signature is fine.
	both(MSR_BIOS_SIGN_ID, MSR_BIOS_SIGN_ID),
	both(MSR_PMC0, MSR_PMC7),
	read(MSR_PLATFORM_INFO, MSR_PLATFORM_INFO),
	both(MSR_UMWAIT_CONTROL, MSR_UMWAIT_CONTROL),
	read(MSR_PKG_CST_CONFIG_CONTROL, MSR_PKG_CST_CONFIG_CONTROL),
	both(MSR_MPERF, MSR_APERF),
	read(MSR_MTRR_CAP, MSR_MTRR_CAP),
	read(MSR_ARCH_CAPABILITIES, MSR_ARCH_CAPABILITIES),
	both(MSR_FLUSH_CMD, MSR_FLUSH_CMD),
	both(MSR_TSX_FORCE_ABORT, MSR_TSX_FORCE_ABORT),
	both(MSR_TSX_CTRL, MSR_MCU_OPT_CTRL),
	both(MSR_SYSENTER_CS, MSR_SYSENTER_EIP),
	both(MSR_MCG_CAP, MSR_MCG_CTL),
	both(MSR_PERFEVTSEL0, MSR_PERFEVTSEL7),
	read(MSR_PERF_STATUS, MSR_PERF_STATUS),
	both(MSR_PERF_CTL, MSR_THERM_STATUS),
	// Writes to the Misc Enable are intercepted, because some of its bits affect `cpuid`.
	read(MSR_MISC_ENABLE, MSR_MISC_ENABLE),
	read(MSR_TEMPERATURE_TARGET, MSR_TEMPERATURE_TARGET),
	read(MSR_TURBO_RATIO_LIMIT, MSR_TURBO_RATIO_LIMIT),
	both(MSR_ENERGY_PERF_BIAS, MSR_PACKAGE_THERM_INTERRUPT),
	both(MSR_XFD, MSR_XFD_ERR),
	both(MSR_LBR_SELECT, MSR_LASTBRANCH_TOS),
	both(MSR_DEBUG_CONTROL, MSR_LAST_EXCEPTION_TO_IP),
	both(MSR_MTRR_PHYS_BASE0, MSR_MTRR_PHYS_MASK7),
	both(MSR_MTRR_FIX64K_00000, MSR_MTRR_FIX64K_00000),
	both(MSR_MTRR_FIX16K_80000, MSR_MTRR_FIX16K_A0000),
	both(MSR_MTRR_FIX4K_C0000, MSR_MTRR_FIX4K_F8000),
	both(MSR_PAT, MSR_PAT),
	both(MSR_MC0_CTL2, MSR_MC31_CTL2),
	both(MSR_MTRR_DEF_TYPE, MSR_MTRR_DEF_TYPE),
	both(MSR_FIXED_CTR0, MSR_FIXED_CTR2),
	both(MSR_PERF_METRICS, MSR_PERF_METRICS),
	read(MSR_PERF_CAPABILITIES, MSR_PERF_CAPABILITIES),
	both(MSR_FIXED_CTR_CTRL, MSR_PERF_GLOBAL_OVF_CTRL),
	both(MSR_MC0_CTL, MSR_MC31_MISC),
	both(MSR_A_PMC0, MSR_A_PMC7),
	both(MSR_MCG_EXT_CTL, MSR_MCG_EXT_CTL),
	read(MSR_RAPL_POWER_UNIT, MSR_RAPL_POWER_UNIT),
	read(MSR_PKG_ENERGY_STATUS, MSR_PKG_ENERGY_STATUS),
	read(MSR_DRAM_ENERGY_STATUS, MSR_DRAM_ENERGY_STATUS),
	read(MSR_PP0_ENERGY_STATUS, MSR_PP0_ENERGY_STATUS),
	read(MSR_PP1_ENERGY_STATUS, MSR_PP1_ENERGY_STATUS),
	read(MSR_PLATFORM_ENERGY_STATUS, MSR_PPERF),
	both(MSR_LASTBRANCH_0_FROM_IP, MSR_LASTBRANCH_31_FROM_IP),
	both(MSR_U_CET, MSR_ISST_ADDR),
	both(MSR_LASTBRANCH_0_TO_IP, MSR_LASTBRANCH_31_TO_IP),
	both(MSR_TSC_DEADLINE, MSR_PKRS),
	both(MSR_PM_ENABLE, MSR_HWP_STATUS),
	// x2APIC MSRs. Writes to the ICR are intercepted in order to filter INIT and Startup-IPI.
	both(MSR_X2APIC_MSR_START, MSR_X2APIC_ICR - 1),
	read(MSR_X2APIC_ICR, MSR_X2APIC_ICR),
	both(MSR_X2APIC_ICR + 1, MSR_X2APIC_MSR_END),
	both(MSR_XSS, MSR_XSS),
	both(MSR_LBR_INFO_0, MSR_LBR_INFO_31),
	// AMD64 MSRs. EFER is switched by the VMCS.
	both(MSR_EFER, MSR_SFMASK),
	both(MSR_FS_BASE, MSR_TSC_AUX),
];

// Verify that the MSRs virtualized (or hidden) by NoirVisor are not whitelisted by mistake.
const _: () = assert!(
	intercepted_by_design(
		VT_MSR_WHITELIST,
		// MSRs whose reads and writes are both intercepted.
		&[
			MSR_BIOS_UPDATE_TRIGGER,
			MSR_MISC_FEATURE_ENABLES,
			MSR_PEBS_ENABLE,
			MSR_PEBS_DATA_CFG,
			MSR_PEBS_LD_LAT,
			MSR_PEBS_FRONTEND,
			MSR_DS_AREA,
			MSR_VMX_BASIC,
			MSR_VMX_PIN_BASED_CTLS,
			MSR_VMX_PROC_BASED_CTLS,
			MSR_VMX_EXIT_CTLS,
			MSR_VMX_ENTRY_CTLS,
			MSR_VMX_MISC,
			MSR_VMX_CR0_FIXED0,
			MSR_VMX_CR0_FIXED1,
			MSR_VMX_CR4_FIXED0,
			MSR_VMX_CR4_FIXED1,
			MSR_VMX_VMCS_ENUM,
			MSR_VMX_PROC_BASED_CTLS2,
			MSR_VMX_EPT_VPID_CAP,
			MSR_VMX_TRUE_PIN_BASED_CTLS,
			MSR_VMX_TRUE_PROC_BASED_CTLS,
			MSR_VMX_TRUE_EXIT_CTLS,
			MSR_VMX_TRUE_ENTRY_CTLS,
			MSR_VMX_VMFUNC,
			MSR_VMX_PROC_BASED_CTLS3,
			MSR_VMX_EXIT_CTLS2,
		],
		// MSRs whose writes are intercepted.
		&[MSR_APIC_BASE, MSR_FEATURE_CONTROL, MSR_MISC_ENABLE, MSR_X2APIC_ICR],
	),
	"An MSR virtualized by NoirVisor is whitelisted in the MSR-Bitmap!"
);

/// ## `vt_msr_bitmap_bit` function
/// Locates the interception bit of reads (if `write` is false) or writes (if `write` is true) of MSR `index` in the MSR-Bitmap. \
/// The MSR-Bitmap consists of four 1KiB bitmaps: reads of low MSRs, reads of high MSRs, writes of low MSRs and writes of high MSRs.
pub const fn vt_msr_bitmap_bit(index: u32, write: bool) -> Option<u32>
{
	let base = match index
	{
		0..0x2000 => index,
		0xC0000000..0xC0002000 => index - 0xC0000000 + 0x2000,
		_ => return None,
	};
	Some(if write { base + 0x4000 } else { base })
}

/// ## `apply_msr_whitelist` function
/// Clears the interception bits of whitelisted MSRs in the MSR-Bitmap. \
/// The MSR-Bitmap must have been filled with ones (i.e.: intercept everything) before calling this function.
pub(super) fn apply_msr_whitelist(msr_bitmap: &mut RefBitmap<32768>)
{
	crate::cvm_core::x86::msr::apply_msr_whitelist(VT_MSR_WHITELIST, msr_bitmap, vt_msr_bitmap_bit);
}
