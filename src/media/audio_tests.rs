/*
 * This file is part of mr-gpl-helper.
 *
 * mr-gpl-helper is free software: you can redistribute it and/or modify it under the terms of the GNU General Public
 * License as published by the Free Software Foundation, version 3.
 *
 * mr-gpl-helper is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied
 * warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License along with mr-gpl-helper. If not, see
 * <https://www.gnu.org/licenses/>.
 */

use super::*;

#[test]
fn peaks_are_as_many_as_asked() {
    let values: Vec<f32> = (0..100).map(|i| i as f32 / 100.0).collect();
    let few = peaks(&values, 10);
    assert_eq!(few.len(), 10);
    // Each the largest of its tenth.
    assert_eq!(few[0], (0.09f32 * 255.0).round() as u8);
    assert_eq!(few[9], (0.99f32 * 255.0).round() as u8);
    let many = peaks(&values, 4000);
    assert_eq!(many.len(), 4000);
    assert_eq!(many[0], 0);
    assert_eq!(many[3999], (0.99f32 * 255.0).round() as u8);
    assert_eq!(peaks(&[0.5], 3), vec![128, 128, 128]);
    assert!(peaks(&[], 3).is_empty());
}

#[test]
fn bins_hold_each_tens_of_milliseconds_loudest_sample() {
    let mut bins = Bins::default();
    for i in 0..(BIN_SAMPLES * 3 + 5) {
        bins.add(if i == BIN_SAMPLES + 3 { -0.75 } else { 0.1 });
    }
    bins.add(f32::NAN);
    bins.add(4.0);
    assert_eq!(bins.samples, (BIN_SAMPLES * 3 + 7) as u64);
    let values = bins.finish();
    assert_eq!(values.len(), 4);
    assert_eq!(values[1], 0.75);
    assert_eq!(values[3], 1.0);
}
