/*
 * NoirVisor Core in Rust
 *
 * Copyright (c) Zero Tang, 2018-2026. All rights reserved.
 *
 * This file handles rdmsr/wrmsr instructions for NoirVisor CVM Guests.
 *
 * This program is distributed in the hope that it will be useful, but
 * without any warranty (no matter implied warranty or merchantability
 * or fitness for a particular purpose, etc.).
 */

use pastey::paste;

use super::{custom::SvmCustomVcpu, vmcb::VmcbOps};
use crate::{cvm_core::x86::msr::MsrHandlerOps, xpf_core::x86::msr::Efer};

// Reduce the effort for defining the MSRs that simply forward accesses to the VMCB.
macro_rules! handle_straightforward_msr {
	($($name:ident),*) => {
		paste! {
			$(
				fn [<handle_ $name>](&mut self, write: bool, value: &mut u64) -> bool
				{
					if write
					{
						self.[<write_ $name>](*value);
					}
					else
					{
						*value = self.[<read_ $name>]();
					}
					true
				}
			)*
		}
	};
}

impl MsrHandlerOps for SvmCustomVcpu
{
	handle_straightforward_msr!(sysenter_cs, sysenter_esp, sysenter_eip, pat, star, lstar, cstar, sfmask, kgsbase);

	fn handle_efer(&mut self, write: bool, value: &mut u64) -> bool
	{
		if !write
		{
			*value = self.read_efer().with_svme(self.shadow_bits.svme()).into_bits();
			return true;
		}
		// Check if EFER bits are valid.
		const MASK: Efer = Efer::new().with_sce(true).with_lme(true).with_lma(true).with_nxe(true);
		let new_val = Efer::from_bits(*value);
		if (new_val.into_bits() & MASK.into_bits()) != new_val.into_bits()
		{
			// New EFER value is invalid. Throw #GP(0) back...
			false
		}
		else if new_val.lma() && !new_val.lme()
		{
			// LME must be set if LMA is set!
			false
		}
		else
		{
			self.shadow_bits.set_svme(new_val.svme());
			self.write_efer(new_val.with_svme(true));
			true
		}
	}
}
