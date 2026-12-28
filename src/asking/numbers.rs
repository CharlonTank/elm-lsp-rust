//! The numbers of questions, as an agent reads and writes them

/// The most questions that one range names
const LONGEST_RANGE: usize = 10_000;
/// The most digits of a number, which is far more than any question has
const DIGITS: usize = 6;

/// "3, 5-9" for the numbers 3, 5, 6, 7, 8 and 9
pub(crate) fn in_ranges(numbers: &[usize]) -> String {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for number in numbers {
        match ranges.last_mut() {
            Some((_, last)) if *last + 1 == *number => *last = *number,
            _ => ranges.push((*number, *number)),
        }
    }
    let written = ranges.iter().map(|(first, last)| match first == last {
        true => first.to_string(),
        false => format!("{first}-{last}"),
    });
    written.collect::<Vec<_>>().join(", ")
}

/// The numbers that "3, 5-9" stands for, or `None` where it does not read as that
pub(crate) fn from_ranges(written: &str) -> Option<Vec<usize>> {
    let mut numbers = Vec::new();
    for part in written.split(',') {
        // As the answer has it in front of a question
        let part = part.trim();
        let part = part.strip_prefix('[').unwrap_or(part);
        let part = part.strip_suffix(']').unwrap_or(part);
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let (first, last) = (number_of(first)?, number_of(last)?);
        if last < first || last - first > LONGEST_RANGE {
            return None;
        }
        numbers.extend(first..=last);
    }
    Some(numbers)
}

fn number_of(written: &str) -> Option<usize> {
    let digits = written.trim();
    let is_number = digits.bytes().all(|digit| digit.is_ascii_digit());
    let number = digits.parse().ok();
    number.filter(|_| is_number && digits.len() <= DIGITS)
}

pub(crate) fn not_numbers(written: &str) -> String {
    format!("\"{written}\" is neither the number of a question nor a range such as \"3-7\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_that_follow_each_other_are_a_range() {
        assert_eq!(in_ranges(&[3, 5, 6, 7, 9]), "3, 5-7, 9");
        assert_eq!(in_ranges(&[1, 2]), "1-2");
        assert_eq!(in_ranges(&[]), "");
        for (written, numbers) in [
            ("3", vec![3]),
            ("3, 5-7,9", vec![3, 5, 6, 7, 9]),
            ("[4]", vec![4]),
            (" [2 - 3] ", vec![2, 3]),
        ] {
            assert_eq!(from_ranges(written), Some(numbers), "{written}");
        }
        for written in [
            "", "a", "3,", "7-3", "1-", "-3", "+3", "1234567", "1-20000", "1.5",
        ] {
            assert_eq!(from_ranges(written), None, "{written}");
        }
    }
}
