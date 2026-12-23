#[derive(Debug, PartialEq)]
pub struct Seconds(pub u32);

pub fn zero() -> Seconds {
    Seconds(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_is_zero() {
        assert_eq!(zero(), Seconds(0));
    }
}
