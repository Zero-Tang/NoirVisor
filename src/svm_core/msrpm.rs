/*
 * NoirVisor Core in Rust
 *
 * Copyright (c) Zero Tang, 2018-2026. All rights reserved.
 *
 * This file defines the MSR Permission Map of the subverted host for AMD-V.
 *
 * This program is distributed in the hope that it will be useful, but
 * without any warranty (no matter implied warranty or merchantability
 * or fitness for a particular purpose, etc.).
 */

use static_collections::bitmap::RefBitmap;

use super::{amd64::msr::*, vmcb::svm_msrpm_bit};
use crate::{
	cvm_core::x86::msr::{MsrPassThrough, both, intercepted_by_design, read},
	xpf_core::x86::msr::*,
};

/// ## MSR Whitelist
/// The MSR Permission Map of the subverted host intercepts every MSR access, except the ones listed here. \
/// An intercepted MSR access that the shared MSR handlers don't virtualize throws `#GP(0)` into the guest.
///
/// NoirVisor passes the MCE/MCA features of `cpuid` through, so every machine-check MSR covered by the MSR Permission Map
/// is passed through as well.
///
/// MSRs outside the ranges covered by the MSR Permission Map are always intercepted, regardless of this list.
static SVM_MSR_WHITELIST: &[MsrPassThrough] = &[
	// Standard MSRs
	// Legacy machine-check address and type MSRs.
	both(MSR_MC_ADDR, MSR_MC_TYPE),
	both(MSR_TSC, MSR_TSC),
	// Writes to the APIC Base are intercepted in order to track the mode of the Local APIC.
	read(MSR_APIC_BASE, MSR_APIC_BASE),
	both(MSR_SPEC_CTRL, MSR_PRED_CMD),
	both(MSR_PATCH_LEVEL, MSR_PATCH_LEVEL),
	both(MSR_MPERF, MSR_APERF),
	read(MSR_MTRR_CAP, MSR_MTRR_CAP),
	both(MSR_SYSENTER_CS, MSR_SYSENTER_EIP),
	both(MSR_MCG_CAP, MSR_MCG_CTL),
	both(MSR_DEBUG_CONTROL, MSR_LAST_EXCEPTION_TO_IP),
	both(MSR_MTRR_PHYS_BASE0, MSR_MTRR_PHYS_MASK7),
	both(MSR_MTRR_FIX64K_00000, MSR_MTRR_FIX64K_00000),
	both(MSR_MTRR_FIX16K_80000, MSR_MTRR_FIX16K_A0000),
	both(MSR_MTRR_FIX4K_C0000, MSR_MTRR_FIX4K_F8000),
	both(MSR_PAT, MSR_PAT),
	both(MSR_MTRR_DEF_TYPE, MSR_MTRR_DEF_TYPE),
	both(MSR_MC0_CTL, MSR_MC31_MISC),
	both(MSR_U_CET, MSR_ISST_ADDR),
	// x2APIC MSRs. Writes to the ICR are intercepted in order to filter INIT and Startup-IPI.
	both(MSR_X2APIC_MSR_START, MSR_X2APIC_ICR - 1),
	read(MSR_X2APIC_ICR, MSR_X2APIC_ICR),
	both(MSR_X2APIC_ICR + 1, MSR_X2APIC_MSR_END),
	both(MSR_XSS, MSR_XSS),
	// AMD64 MSRs. (EFER is intercepted.)
	both(MSR_STAR, MSR_SFMASK),
	read(MSR_MPERF_READ_ONLY, MSR_IRPERF),
	both(MSR_FS_BASE, MSR_TSC_AUX),
	both(MSR_PERF_CNTR_GLOBAL_STATUS, MSR_PERF_CNTR_GLOBAL_STATUS_CLR),
	both(MSR_MC4_MISC1, MSR_MCA_INTR_CFG),
	// AMD Model-Specific MSRs
	both(MSR_PERF_LEGACY_CTL0, MSR_PERF_LEGACY_CTR3),
	both(MSR_SYSCFG, MSR_SYSCFG),
	// Writes to HWCR are intercepted in order to filter its bits.
	read(MSR_HWCR, MSR_HWCR),
	both(MSR_HWCR + 1, MSR_TOP_MEM),
	both(MSR_TOP_MEM2, MSR_TOP_MEM2),
	both(MSR_NB_CFG, MSR_NB_CFG),
	both(MSR_PATCH_LOADER, MSR_PATCH_LOADER),
	both(MSR_MCA_CTL_MASK0, MSR_MCA_CTL_MASK7),
	read(MSR_MMIO_CFG_BASE, MSR_MMIO_CFG_BASE),
	both(MSR_PSTATE_CURRENT_LIMIT, MSR_PSTATE_DEF7),
	read(MSR_CSTATE_BASE_ADDR, MSR_CSTATE_BASE_ADDR),
	read(MSR_SMBASE, MSR_SMM_MASK),
	// The processor always returns zero on reads to the SVM and SMM keys.
	read(MSR_SVM_KEY, MSR_SMM_KEY),
	both(MSR_VIRT_SPEC_CTRL, MSR_VIRT_SPEC_CTRL),
	both(MSR_OSVW_ID_LENGTH, MSR_OSVW_STATUS),
	both(MSR_PERF_CTL0, MSR_PERF_CTR5),
	both(MSR_L3_PERF_CTL0, MSR_DF_PERF_CTR3),
	read(MSR_RAPL_PWR_UNIT, MSR_PKG_ENERGY_STAT),
	both(MSR_CPPC_CAP1, MSR_CPPC_STATUS),
	read(MSR_PPIN_CTL, MSR_PPIN),
	both(MSR_CPUID_7_FEATURES, MSR_CPUID_EXT_FEATURES),
	both(MSR_DR1_ADDR_MASK, MSR_DR3_ADDR_MASK),
	both(MSR_LS_CFG, MSR_IBS_BR_TARGET),
];

// Verify that the MSRs virtualized by NoirVisor are not whitelisted by mistake.
const _: () = assert!(
	intercepted_by_design(
		SVM_MSR_WHITELIST,
		// MSRs whose reads and writes are both virtualized.
		&[MSR_EFER, MSR_TSC_RATIO, MSR_VMCR, MSR_IGNNE, MSR_SMM_CTRL, MSR_HSAVE_PA],
		// MSRs whose writes are virtualized.
		&[MSR_APIC_BASE, MSR_X2APIC_ICR, MSR_HWCR, MSR_SVM_KEY, MSR_SMM_KEY],
	),
	"An MSR virtualized by NoirVisor is whitelisted in the MSR Permission Map!"
);

/// ## `apply_msr_whitelist` function
/// Clears the interception bits of whitelisted MSRs in the MSR Permission Map. \
/// The MSR Permission Map must have been filled with ones (i.e.: intercept everything) before calling this function.
pub(super) fn apply_msr_whitelist(msrpm: &mut RefBitmap<65536>)
{
	crate::cvm_core::x86::msr::apply_msr_whitelist(SVM_MSR_WHITELIST, msrpm, svm_msrpm_bit);
}
