use tt_cache_run::Change;

/// Prints the changes as code for the shell that evaluates it.
pub fn print(changes: &[Change]) {
    for change in changes {
        match change {
            Change::Set(name, value) => println!("export {name}={}", quoted(value)),
            Change::Unset(name) => println!("unset {name}"),
        }
    }
}

fn quoted(value: &str) -> String {
    let plain = value.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-+:@%,=".contains(&b));
    if plain { value.to_owned() } else { format!("'{}'", value.replace('\'', r"'\''")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_survives_a_shell() {
        assert_eq!(quoted("/tmp/job-1/store"), "/tmp/job-1/store");
        assert_eq!(quoted("/tmp/it's $HOME"), r"'/tmp/it'\''s $HOME'");
    }
}
