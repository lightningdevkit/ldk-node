// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::collections::BTreeMap;

use lightning::impl_writeable_tlv_based;
use lightning::util::ser::{Readable, Writeable};

use crate::liquidity::client::lsps2::router::LSPS2LeaseParameters;
use crate::payment::store::LSPS2Parameters;

pub(crate) const LDK_NODE_BOLT12_PAYMENT_METADATA_KEY: u64 = 0;

/// Metadata carried in BOLT11 invoice metadata or BOLT12 payment-context metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaymentMetadata {
	/// Fee limits retained until payment claim to validate the LSP's withholding.
	pub(crate) lsps2_parameters: Option<LSPS2Parameters>,
	/// Single-use routing parameters consumed while constructing blinded payment paths.
	pub(crate) lsps2_lease_parameters: Option<LSPS2LeaseParameters>,
}

impl PaymentMetadata {
	pub(crate) fn encode_as_bolt12_payment_metadata(&self) -> BTreeMap<u64, Vec<u8>> {
		let mut metadata = BTreeMap::new();
		metadata.insert(LDK_NODE_BOLT12_PAYMENT_METADATA_KEY, self.encode());
		metadata
	}

	pub(crate) fn decode_from_bolt12_payment_metadata(
		payment_metadata: &BTreeMap<u64, Vec<u8>>,
	) -> Option<Self> {
		payment_metadata
			.get(&LDK_NODE_BOLT12_PAYMENT_METADATA_KEY)
			.and_then(|encoded| Self::read(&mut &encoded[..]).ok())
	}

	/// Removes the LSPS2 fee limits from our entry in `payment_metadata`, leaving all other
	/// entries untouched.
	pub(crate) fn strip_lsps2_parameters_from_bolt12_payment_metadata(
		payment_metadata: &mut BTreeMap<u64, Vec<u8>>,
	) {
		let Some(mut metadata) = Self::decode_from_bolt12_payment_metadata(payment_metadata) else {
			return;
		};
		if metadata.lsps2_parameters.take().is_some() {
			payment_metadata.insert(LDK_NODE_BOLT12_PAYMENT_METADATA_KEY, metadata.encode());
		}
	}
}

impl_writeable_tlv_based!(PaymentMetadata, {
	(0, lsps2_parameters, option),
	(1, lsps2_lease_parameters, option),
});

#[cfg(test)]
mod tests {
	use bitcoin::secp256k1::{PublicKey, Secp256k1, SecretKey};
	use lightning::util::ser::{Readable, Writeable};

	use super::*;

	#[test]
	fn empty_metadata_roundtrips() {
		let metadata = PaymentMetadata { lsps2_parameters: None, lsps2_lease_parameters: None };

		let encoded = metadata.encode();
		let decoded = PaymentMetadata::read(&mut &*encoded).unwrap();

		assert_eq!(metadata, decoded);
	}

	#[test]
	fn lsps2_parameters_roundtrip() {
		let lsps2_parameters = LSPS2Parameters {
			max_total_opening_fee_msat: Some(42_000),
			max_proportional_opening_fee_ppm_msat: Some(17_000),
			min_opening_fee_msat: 1_000,
		};
		let metadata = PaymentMetadata {
			lsps2_parameters: Some(lsps2_parameters),
			lsps2_lease_parameters: None,
		};

		let encoded = metadata.encode();
		let decoded = PaymentMetadata::read(&mut &*encoded).unwrap();

		assert_eq!(metadata, decoded);
	}

	#[test]
	fn bolt12_metadata_roundtrips() {
		let metadata = PaymentMetadata {
			lsps2_parameters: Some(LSPS2Parameters {
				max_total_opening_fee_msat: Some(42_000),
				max_proportional_opening_fee_ppm_msat: None,
				min_opening_fee_msat: 0,
			}),
			lsps2_lease_parameters: None,
		};

		let encoded = metadata.encode_as_bolt12_payment_metadata();

		assert_eq!(PaymentMetadata::decode_from_bolt12_payment_metadata(&encoded), Some(metadata));
	}

	#[test]
	fn stripping_lsps2_parameters_only_rewrites_our_entry() {
		let lease_parameters = LSPS2LeaseParameters {
			lsp_node_id: PublicKey::from_secret_key(
				&Secp256k1::new(),
				&SecretKey::from_slice(&[11; 32]).unwrap(),
			),
			intercept_scid: 42,
			cltv_expiry_delta: 48,
			payment_size_msat: Some(3_000),
		};
		let mut encoded = PaymentMetadata {
			lsps2_parameters: Some(LSPS2Parameters {
				max_total_opening_fee_msat: Some(42_000),
				max_proportional_opening_fee_ppm_msat: None,
				min_opening_fee_msat: 0,
			}),
			lsps2_lease_parameters: Some(lease_parameters),
		}
		.encode_as_bolt12_payment_metadata();
		encoded.insert(7, vec![1, 2, 3]);

		PaymentMetadata::strip_lsps2_parameters_from_bolt12_payment_metadata(&mut encoded);

		assert_eq!(
			PaymentMetadata::decode_from_bolt12_payment_metadata(&encoded),
			Some(PaymentMetadata {
				lsps2_parameters: None,
				lsps2_lease_parameters: Some(lease_parameters)
			})
		);
		assert_eq!(encoded.get(&7), Some(&vec![1, 2, 3]));
		assert_eq!(encoded.len(), 2);
	}

	#[test]
	fn stripping_lsps2_parameters_keeps_foreign_metadata() {
		let mut without_our_entry = BTreeMap::new();
		without_our_entry.insert(7, vec![1, 2, 3]);
		let mut undecodable_entry = without_our_entry.clone();
		undecodable_entry.insert(LDK_NODE_BOLT12_PAYMENT_METADATA_KEY, vec![0xff]);

		for mut metadata in [BTreeMap::new(), without_our_entry, undecodable_entry] {
			let expected = metadata.clone();
			PaymentMetadata::strip_lsps2_parameters_from_bolt12_payment_metadata(&mut metadata);
			assert_eq!(metadata, expected);
		}
	}
}
