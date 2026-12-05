/*
 * NoirVisor Core in Rust
 *
 * Copyright (c) Zero Tang, 2018-2026. All rights reserved.
 *
 * This file defines Microsoft TLFS for NoirVisor Core in Rust.
 *
 * This program is distributed in the hope that it will be useful, but
 * without any warranty (no matter implied warranty or merchantability
 * or fitness for a particular purpose, etc.).
 */

pub mod cpuid;
pub mod hvcall;
pub mod msr;

/// ## `MshvVcpuOps` trait
/// The vCPU operations required by the Microsoft TLFS emulation.
pub trait MshvVcpuOps
{
	/// ## `mshv_context` method
	/// Returns the Microsoft TLFS context of the vCPU.
	fn mshv_context(&mut self) -> &mut MshvVcpuContext;

	/// ## `inform_apic_icr` method
	/// Sends an IPI on behalf of the guest, as if the guest wrote `icr_hi:icr_lo` into the ICR of the Local APIC.
	fn inform_apic_icr(&mut self, icr_lo: u32, icr_hi: u32);

	/// ## `in_long_mode` method
	/// Checks if the guest is executing 64-bit code.
	fn in_long_mode(&self) -> bool;

	/// ## `get_vp_index` method
	/// Returns the virtual processor index of the vCPU.
	fn get_vp_index(&self) -> u32;
}

/// ## `MshvVcpuContext` structure
/// The per-vCPU state of the Microsoft TLFS synthetic MSRs.
#[derive(Default)]
pub struct MshvVcpuContext
{
	pub hypercall_gpfn: u64,
	pub guest_os_id: u64,
	/// Guest crash parameters `HV_X64_MSR_CRASH_P0` - `HV_X64_MSR_CRASH_P4`.
	pub crash_params: [u64; 5],
	/// The value of `HV_X64_MSR_VP_ASSIST_PAGE`.
	pub vp_assist_page: u64,
}

#[allow(dead_code)]
pub mod status
{
	pub struct HvStatus(u16);

	macro_rules! define {
		($name:tt,$value:literal) => {
			pub const $name: Self = Self($value);
		};
	}

	impl HvStatus
	{
		define!(SUCCESS, 0x0);
		define!(INVALID_HYPERCALL_CODE, 0x2);
		define!(INVALID_HYPERCALL_INPUT, 0x3);
		define!(INVALID_ALIGNMENT, 0x4);
		define!(INVALID_PARAMETER, 0x5);
		define!(ACCESS_DENIED, 0x6);
		define!(INVALID_PARTITION_STATE, 0x7);
		define!(OPERATION_DENIED, 0x8);
		define!(UNKNOWN_PROPERTY, 0x9);
		define!(PROPERTY_VALUE_OUT_OF_RANGE, 0xA);
		define!(INSUFFICIENT_MEMORY, 0xB);
		define!(PARTITION_TOO_DEEP, 0xC);
		define!(INVALID_PARTITION_ID, 0xD);
		define!(INVALID_VP_INDEX, 0xE);
		define!(INVALID_PORT_ID, 0x11);
		define!(INVALID_CONNECTION_ID, 0x12);
		define!(NOT_ACKNOWLDGED, 0x14);
		define!(INVALID_VP_STATE, 0x15);
		define!(ACKNOWLEDGED, 0x16);
		define!(INVALID_SAVE_RESTORE_STATE, 0x17);
		define!(INVALID_SYNIC_STATE, 0x18);
		define!(OBJECT_IN_USE, 0x19);
		define!(INVALID_PROXIMITY_DOMAIN_INFO, 0x1A);
		define!(NO_DATA, 0x1B);
		define!(INACTIVE, 0x1C);
		define!(NO_RESOURCES, 0x1D);
		define!(FEATURE_UNAVAILABLE, 0x1E);
		define!(PARTIAL_PACKET, 0x1F);
		define!(PROCESSOR_FEATURE_NOT_SUPPORTED, 0x20);
		define!(PROCESSOR_CACHE_LINE_FLUSH_SIZE_INCOMPATIBLE, 0x30);
		define!(INSUFFICIENT_BUFFER, 0x33);
		define!(INCOMPATIBLE_PROCESSOR, 0x37);
		define!(INSUFFICIENT_DEVICE_DOMAINS, 0x38);
		define!(CPUID_FEATURE_VALIDATION_ERROR, 0x3C);
		define!(CPUID_XSAVE_FEATURE_VALIDATION_ERROR, 0x3D);
		define!(PROCESSOR_STARTUP_TIMEOUT, 0x3E);
		define!(SMX_ENABLED, 0x3F);
		define!(INVALID_LP_INDEX, 0x41);
		define!(INVALID_REGISTER_VALUE, 0x50);
		define!(NX_NOT_DETECTED, 0x55);
		define!(INVALID_DEVICE_ID, 0x57);
		define!(INVALID_DEVICE_STATE, 0x58);
		define!(PENDING_PAGE_REQUESTS, 0x59);
		define!(PAGE_REQUEST_INVALID, 0x60);
		define!(OPERFATION_FAILED, 0x71);
		define!(NOT_ALLOWED_WITH_NESTED_VIRT_ACTIVE, 0x72);
	}
}
