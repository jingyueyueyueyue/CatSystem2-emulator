//! Shared CatSystem2 random stream used by the motion and particle VMs.

#[derive(Clone, Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub(super) struct Mt19937 {
    words: [u32; 624],
    cursor: usize,
}

impl Mt19937 {
    pub(super) fn seeded(mut seed: u32) -> Self {
        let words = std::array::from_fn(|_| {
            let upper = seed & 0xffff_0000;
            seed = seed.wrapping_mul(69_069).wrapping_add(1);
            let word = upper | (seed >> 16);
            seed = seed.wrapping_mul(69_069).wrapping_add(1);
            word
        });
        Self { words, cursor: 624 }
    }

    pub(super) fn next(&mut self) -> u32 {
        if self.cursor == self.words.len() {
            for index in 0..624 {
                let adjacent = if index == 623 { 0 } else { index + 1 };
                let remote = if index < 227 { index + 397 } else { index - 227 };
                let joined = (self.words[index] & 0x8000_0000)
                    | (self.words[adjacent] & 0x7fff_ffff);
                let odd = 0_u32.wrapping_sub(joined & 1);
                self.words[index] = self.words[remote] ^ (joined >> 1) ^ (odd & 0x9908_b0df);
            }
            self.cursor = 0;
        }
        let mut word = self.words[self.cursor];
        self.cursor += 1;
        word ^= word >> 11;
        word ^= (word << 7) & 0x9d2c_5680;
        word ^= (word << 15) & 0xefc6_0000;
        word ^ (word >> 18)
    }
}
