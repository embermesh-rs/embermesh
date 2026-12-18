/// Sorts `v` by `key`, ascending (a shell sort). Small on purpose: the standard library's sort
/// is instantiated once per element type and costs about 1.5 KiB of flash each, and these lists
/// are sorted rarely.
#[inline(never)]
pub(crate) fn sort_by_key<T, K: Ord>(v: &mut [T], key: impl Fn(&T) -> K) {
    for gap in [701usize, 301, 132, 57, 23, 10, 4, 1] {
        for i in gap..v.len() {
            let mut j = i;
            while j >= gap && key(&v[j - gap]) > key(&v[j]) {
                v.swap(j, j - gap);
                j -= gap;
            }
        }
    }
}

#[cfg(test)]
mod sort_tests {
    use super::sort_by_key;
    use alloc::{string::String, vec, vec::Vec};

    #[test]
    fn sorts_by_key_whatever_the_length_and_order() {
        for n in [0usize, 1, 2, 3, 9, 10, 11, 58, 300, 1000] {
            let mut v: Vec<u32> = (0..n as u32)
                .map(|i| i.wrapping_mul(2_654_435_761) % 97)
                .collect();
            let mut want = v.clone();
            want.sort_unstable();
            sort_by_key(&mut v, |&x| x);
            assert_eq!(v, want, "{n}");
        }
        let mut v = vec![(1u8, 'a'), (3, 'b'), (2, 'c')];
        sort_by_key(&mut v, |p| core::cmp::Reverse(p.0));
        assert_eq!(v.iter().map(|p| p.1).collect::<String>(), "bca");
    }
}
