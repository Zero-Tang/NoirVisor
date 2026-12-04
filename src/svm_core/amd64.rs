/*
 * NoirVisor Core in Rust
 *
 * Copyright (c) Zero Tang, 2018-2026. All rights reserved.
 *
 * This file defines AMD64-specific constants for NoirVisor Core in Rust.
 *
 * This program is distributed in the hope that it will be useful, but
 * without any warranty (no matter implied warranty or merchantability
 * or fitness for a particular purpose, etc.).
 */

// CPUID
pub mod cpuid
{
	use core::{arch::x86_64::CpuidResult, slice};

	use bitfield_struct::bitfield;

	use crate::{derive_cpuid_trait, xpf_core::x86::cpuid::CpuidLeaf};

	// List all indices of CPUID.
	pub const CPUID_STD_PLATFORM_QOS_MONITORING: u32 = 0xF;
	pub const CPUID_STD_PLATFORM_QOS_ENFORCEMENT: u32 = 0x10;

	pub const CPUID_EXT_SECURE_VIRTUAL_MACHINE_FEATURE: u32 = 0x8000000A;
	pub const CPUID_EXT_1GB_TLB_CHARACTERISTICS: u32 = 0x80000019;
	pub const CPUID_EXT_INSTRUCTION_OPTIMIZATIONS: u32 = 0x8000001A;
	pub const CPUID_EXT_INSTRUCTION_BASED_SAMPLING_CAPABILITY: u32 = 0x8000001B;
	pub const CPUID_EXT_LIGHTWEIGHT_PROFILING_CAPABILITY: u32 = 0x8000001C;
	pub const CPUID_EXT_CACHE_TOPOLOGY_INFORMATION: u32 = 0x8000001D;
	pub const CPUID_EXT_PROCESSOR_TOPOLOGY_INFORMATION: u32 = 0x8000001E;
	pub const CPUID_EXT_ENCRYPTED_MEMORY_CAPABILITY: u32 = 0x8000001F;
	pub const CPUID_EXT_PLATFORM_QOS_EXTENDED_FEATURE: u32 = 0x80000020;
	pub const CPUID_EXT_EXTENDED_FEATURE_ID2: u32 = 0x80000021;
	pub const CPUID_EXT_EXTENDED_PERFORMANCE_MONITORING_DEBUG: u32 = 0x80000022;
	pub const CPUID_EXT_MULTI_KEY_ENCRYPTED_MEMORY_CAPABILITY: u32 = 0x80000023;
	pub const CPUID_EXT_EXTENDED_CPU_TOPOLOGY_INFORMATION: u32 = 0x80000026;

	// Do not exhaustively enumerate CPUID bit fields. Only list what we are interested.
	// CPUID Flags for Extended Processor and Feature Identifiers.
	/// Use this flag for CPUID[EAX=0x80000001].ECX
	pub const CPUID_SVM: u32 = 0x4;
	/// Use this flag for CPUID[EAX=0x80000001].ECX
	pub const CPUID_SKINIT: u32 = 0x1000;

	// CPUID Flags for SVM Features.
	pub const CPUID_SVM_NPT: u32 = 0x00000001;
	pub const CPUID_SVM_LBR: u32 = 0x00000002;
	pub const CPUID_SVM_LOCK: u32 = 0x00000004;
	pub const CPUID_SVM_NEXT_RIP_SAVING: u32 = 0x00000008;
	pub const CPUID_SVM_TSC_MSR: u32 = 0x00000010;
	pub const CPUID_SVM_VMCB_CLEAN: u32 = 0x00000020;
	pub const CPUID_SVM_FLUSH_BY_ASID: u32 = 0x00000040;
	pub const CPUID_SVM_DECODE_ASSIST: u32 = 0x00000080;
	pub const CPUID_SVM_PMC_VIRTUALIZATION: u32 = 0x00000100;
	pub const CPUID_SVM_PAUSE_FILTER: u32 = 0x00000400;
	pub const CPUID_SVM_PAUSE_FILTER_THRESHOLD: u32 = 0x00001000;
	pub const CPUID_SVM_AVIC: u32 = 0x00002000;
	pub const CPUID_SVM_NESTED_VMLOAD_VMSAVE: u32 = 0x00008000;
	pub const CPUID_SVM_VGIF: u32 = 0x00010000;
	pub const CPUID_SVM_GMET: u32 = 0x00020000;
	pub const CPUID_SVM_X2AVIC: u32 = 0x00040000;
	pub const CPUID_SVM_SSS_CHECK: u32 = 0x00080000;
	pub const CPUID_SVM_SPEC_CTRL_VIRTUALIZATION: u32 = 0x00100000;
	pub const CPUID_SVM_READ_ONLY_GPT: u32 = 0x00200000;
	pub const CPUID_SVM_HOST_MCE_OVERRIDE: u32 = 0x00800000;
	pub const CPUID_SVM_TLBI_CTRL: u32 = 0x01000000;
	pub const CPUID_SVM_VNMI: u32 = 0x02000000;
	pub const CPUID_SVM_VIBS: u32 = 0x04000000;
	pub const CPUID_SVM_EXT_LVT_AVIC_ACCESS_CHANGE: u32 = 0x08000000;
	pub const CPUID_SVM_NESTED_VMCB_ADDRESS_CHECK: u32 = 0x10000000;
	pub const CPUID_SVM_BUS_LOCK_THRESHOLD: u32 = 0x20000000;
	pub const CPUID_SVM_IDLE_HALT_INTERCEPTION: u32 = 0x40000000;

	#[bitfield(u128)]
	pub struct SvmFeatureIdentifier
	{
		pub revision_id: u8,
		#[bits(24)]
		rsvd0: u128,
		pub asid: u32,
		#[bits(6)]
		rsvd1: u128,
		pub x2avic_ext: bool,
		#[bits(25)]
		rsvd2: u128,
		pub npt: bool,
		pub lbr_virt: bool,
		pub svm_lock: bool,
		pub nrips: bool,
		pub tsc_rate_msr: bool,
		pub vmcb_clean: bool,
		pub flush_by_asid: bool,
		pub decode_assists: bool,
		pub pmc_virt: bool,
		rsvd3: bool,
		pub pause_filter: bool,
		rsvd4: bool,
		pub pause_filter_threshold: bool,
		pub avic: bool,
		rsvd5: bool,
		pub vmsave_virt: bool,
		pub vgif: bool,
		pub gmet: bool,
		pub x2avic: bool,
		pub sss_check: bool,
		pub spec_ctrl: bool,
		pub ro_gpt: bool,
		rsvd6: bool,
		pub host_mce_override: bool,
		pub tlbi_ctrl: bool,
		pub vnmi: bool,
		pub ibs_virt: bool,
		pub ext_lvt_access_changes: bool,
		pub nested_virt_vmcb_addr_check: bool,
		pub buslock_threshold: bool,
		pub idle_hlt_intercept: bool,
		rsvd7: bool,
	}

	derive_cpuid_trait!(SvmFeatureIdentifier, 0x8000000A, None);
}

pub mod msr
{
	use bitfield_struct::bitfield;

	pub const MSR_PATCH_LEVEL: u32 = 0x8B;
	pub const MSR_MPERF_READ_ONLY: u32 = 0xC00000E7;
	pub const MSR_IRPERF: u32 = 0xC00000E9;
	pub const MSR_PERF_CNTR_GLOBAL_STATUS: u32 = 0xC0000300;
	pub const MSR_PERF_CNTR_GLOBAL_STATUS_CLR: u32 = 0xC0000302;
	pub const MSR_MC4_MISC1: u32 = 0xC0000408;
	pub const MSR_MCA_INTR_CFG: u32 = 0xC0000410;
	pub const MSR_PERF_LEGACY_CTL0: u32 = 0xC0010000;
	pub const MSR_PERF_LEGACY_CTR3: u32 = 0xC0010007;
	pub const MSR_SYSCFG: u32 = 0xC0010010;
	pub const MSR_HWCR: u32 = 0xC0010015;
	pub const MSR_TOP_MEM: u32 = 0xC001001A;
	pub const MSR_TOP_MEM2: u32 = 0xC001001D;
	pub const MSR_NB_CFG: u32 = 0xC001001F;
	pub const MSR_PATCH_LOADER: u32 = 0xC0010020;
	pub const MSR_MCA_CTL_MASK0: u32 = 0xC0010044;
	pub const MSR_MCA_CTL_MASK7: u32 = 0xC001004B;
	pub const MSR_MMIO_CFG_BASE: u32 = 0xC0010058;
	pub const MSR_CSTATE_BASE_ADDR: u32 = 0xC0010073;
	pub const MSR_OSVW_ID_LENGTH: u32 = 0xC0010140;
	pub const MSR_OSVW_STATUS: u32 = 0xC0010141;
	pub const MSR_PERF_CTL0: u32 = 0xC0010200;
	pub const MSR_PERF_CTR5: u32 = 0xC001020B;
	pub const MSR_L3_PERF_CTL0: u32 = 0xC0010230;
	pub const MSR_DF_PERF_CTR3: u32 = 0xC001024F;
	pub const MSR_RAPL_PWR_UNIT: u32 = 0xC0010299;
	pub const MSR_PKG_ENERGY_STAT: u32 = 0xC001029B;
	pub const MSR_CPPC_CAP1: u32 = 0xC00102B0;
	pub const MSR_CPPC_STATUS: u32 = 0xC00102B4;
	pub const MSR_PPIN_CTL: u32 = 0xC00102F0;
	pub const MSR_PPIN: u32 = 0xC00102F1;
	pub const MSR_CPUID_7_FEATURES: u32 = 0xC0011002;
	pub const MSR_CPUID_EXT_FEATURES: u32 = 0xC0011005;
	pub const MSR_DR1_ADDR_MASK: u32 = 0xC0011019;
	pub const MSR_DR3_ADDR_MASK: u32 = 0xC001101B;
	pub const MSR_LS_CFG: u32 = 0xC0011020;
	pub const MSR_IBS_BR_TARGET: u32 = 0xC001103A;

	// SVM/SMM-related MSRs
	pub const MSR_SMI_TRIG_IO_CYCLE: u32 = 0xC0010056;
	pub const MSR_PSTATE_CURRENT_LIMIT: u32 = 0xC0010061;
	pub const MSR_PSTATE_CONTROL: u32 = 0xC0010062;
	pub const MSR_PSTATE_STATUS: u32 = 0xC0010063;
	pub const MSR_PSTATE_DEF7: u32 = 0xC001006B;
	pub const MSR_TSC_RATIO: u32 = 0xC0010104;
	pub const MSR_SMBASE: u32 = 0xC0010111;
	pub const MSR_SMM_ADDR: u32 = 0xC0010112;
	pub const MSR_SMM_MASK: u32 = 0xC0010113;
	pub const MSR_VMCR: u32 = 0xC0010114;
	pub const MSR_IGNNE: u32 = 0xC0010115;
	pub const MSR_SMM_CTRL: u32 = 0xC0010116;
	pub const MSR_HSAVE_PA: u32 = 0xC0010117;
	pub const MSR_SVM_KEY: u32 = 0xC0010118;
	pub const MSR_SMM_KEY: u32 = 0xC0010119;
	pub const MSR_LOCAL_SMI_STATUS: u32 = 0xC001011A;
	pub const MSR_APIC_DOORBELL: u32 = 0xC001011B;
	pub const MSR_VMPAGE_FLUSH: u32 = 0xC001011E;
	pub const MSR_VIRT_SPEC_CTRL: u32 = 0xC001011F;
	pub const MSR_SVM_GHCB_PA: u32 = 0xC0010130;
	pub const MSR_SEV_STATUS: u32 = 0xC0010131;
	pub const MSR_RMP_BASE: u32 = 0xC0010132;
	pub const MSR_RMP_END: u32 = 0xC0010133;
	pub const MSR_GUEST_TSC_FREQ: u32 = 0xC0010134;

	// SVM-related exceptions
	pub const HYPERVISOR_INJECTION_FAULT: u8 = 28;
	pub const VMM_COMMUNICATION_FAULT: u8 = 29;
	pub const SECURITY_EXCEPTION_FAULT: u8 = 30;

	// SVM Control Register Flags
	#[bitfield(u64)]
	pub struct VmCr
	{
		pub dpd: bool,
		pub r_init: bool,
		pub disa20m: bool,
		pub lock: bool,
		pub svmdis: bool,
		#[bits(59)]
		rsvd: u64,
	}

	// Hardware Configuration Register Flags
	// Only the bits referenced by NoirVisor are named.
	#[bitfield(u64)]
	pub struct Hwcr
	{
		#[bits(18)]
		__: u64,
		pub mc_status_wr_en: bool,
		#[bits(6)]
		__: u64,
		pub cpb_dis: bool,
		pub eff_freq_cnt_mwait: bool,
		#[bits(3)]
		__: u64,
		pub ir_perf_en: bool,
		#[bits(4)]
		__: u64,
		pub cpuid_user_dis: bool,
		#[bits(28)]
		__: u64,
	}

	// SMM Control Register Flags
	#[bitfield(u64)]
	pub struct SmmCtrl
	{
		pub dismiss: bool,
		pub enter: bool,
		pub smi_cycle: bool,
		pub exit: bool,
		pub rsm_cycle: bool,
		#[bits(59)]
		rsvd: u64,
	}
}
