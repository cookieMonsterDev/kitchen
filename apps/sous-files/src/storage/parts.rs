//! How a file is split into the parts of a multipart upload.

use crate::{config::MAX_PARTS, model::Multipart};

const MIB: u64 = 1024 * 1024;

/// Providers demand at least 5 MiB. Larger parts need fewer requests, and are still quick to
/// send again.
const MIN_PART_BYTES: u64 = 16 * MIB;

/// R2 demands that all parts but the last have the same size.
pub fn part_size(file_size: u64) -> u64 {
    let smallest = file_size.div_ceil(MAX_PARTS).next_multiple_of(MIB);
    smallest.max(MIN_PART_BYTES)
}

pub fn part_count(multipart: &Multipart, file_size: u64) -> u64 {
    file_size.div_ceil(multipart.part_size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Provider;

    #[test]
    fn splits_a_file_into_a_limited_number_of_parts() {
        for (size, part_mib, count) in [
            (1, 16, 1),
            (16 * MIB, 16, 1),
            (16 * MIB + 1, 16, 2),
            (16_000 * MIB, 16, 1000),
            (16_000 * MIB + 1, 17, 942),
            (1000 * Provider::Azure.max_put_bytes(), 4000, 1000),
            (1000 * Provider::Aws.max_put_bytes(), 5 * 1024, 1000),
        ] {
            let multipart = Multipart {
                id: String::new(),
                part_size: part_size(size),
            };
            assert_eq!(multipart.part_size, part_mib * MIB, "{size}");
            assert_eq!(part_count(&multipart, size), count, "{size}");
        }
    }
}
