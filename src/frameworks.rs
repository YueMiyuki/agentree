//! Databases that a project names in the settings of its framework instead of a variable.

use crate::dotenv::is_local;
use crate::roles::{host_in_pairs, store_named};

fn is_quote(c: char) -> bool {
    matches!(c, '"' | '\'')
}

/// Whether a file has such settings: of Rails, Spring, Phoenix, Django, .NET or mise.
pub fn is_settings(path: &str) -> bool {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    let (stem, end) = name.rsplit_once('.').unwrap_or((name, ""));
    match end {
        "yml" | "yaml" | "properties" => stem == "database" || stem.starts_with("application"),
        "exs" => stem == "dev",
        "py" => stem.contains("settings") || dir.ends_with("settings"),
        "json" => stem.starts_with("appsettings"),
        "toml" => stem.trim_start_matches('.').starts_with("mise"),
        _ => false,
    }
}

/// What a line says about one of `keys`: the text in `"NAME": "shop"`, or the default in
/// `'NAME': env.get('DB_NAME', 'shop')`.
fn setting<'a>(line: &'a str, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        let (before, rest) = line.split_once(key)?;
        let value = rest.trim_start_matches(is_quote).trim_start().strip_prefix(':')?.trim_start();
        if before.ends_with(|c: char| c.is_alphanumeric() || c == '_') {
            return None;
        }
        let mut texts = value.split(is_quote).skip(1).step_by(2);
        if value.starts_with(is_quote) {
            texts.next()
        } else if value.contains(is_quote) {
            // The first one is the name of a variable.
            texts.nth(1)
        } else {
            // YAML needs no quotes. In Python, where the keys are in capitals, a word without them is a variable.
            value.split_whitespace().next().filter(|_| key.starts_with(char::is_lowercase))
        }
    })
}

/// Whether settings lead to a database on this machine.
pub fn lead_to_database<'a>(lines: impl Iterator<Item = &'a str> + Clone) -> bool {
    let has_address = |line: &str| {
        let is_url = line.split_once("://").is_some_and(|(before, rest)| {
            let scheme = before.rsplit(|c: char| c.is_whitespace() || c == '=' || is_quote(c)).next();
            scheme.and_then(store_named).is_some() && ["localhost", "127.0.0.1"].iter().any(|host| rest.contains(host))
        });
        is_url || line.split(is_quote).filter_map(|text| host_in_pairs(text, "localhost")).any(is_local)
    };
    // Paths of files do not count, nor does a program, as in `database: H2` for Spring.
    let is_program = |text: &str| ["h2", "mysql", "oracle", "postgresql"].contains(&text);
    let is_word = |text: &str| text.chars().all(|c| c.is_alphanumeric() || "_-".contains(c));
    let is_name = |text: &str| is_word(text) && text.contains(char::is_lowercase) && !is_program(text);
    let has_name = |line: &str| setting(line, &["database", "NAME"]).is_some_and(is_name);
    let is_elsewhere = |line: &str| setting(line, &["hostname", "host", "HOST"]).is_some_and(|host| !is_local(host));
    lines.clone().any(has_address) || lines.clone().any(has_name) && !lines.clone().any(is_elsewhere)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_can_lead_to_a_database() {
        for line in [
            "  database: shop_development # mine",
            "  database: \"shop_dev\",",
            "  database: <%= ENV.fetch(\"DB\") { \"shop\" } %>",
            "DATABASES = {'default': {'ENGINE': 'django.db.backends.postgresql', 'NAME': 'shop'}}",
            "        \"NAME\": env(\"DB_NAME\", default=\"shop\"),",
            "    url: jdbc:postgresql://localhost:5432/shop",
            "spring.datasource.url=jdbc:postgresql://${DB_HOST:localhost}/shop",
            "DATABASE_URL = \"postgres://127.0.0.1/shop\"",
            "    \"Default\": \"Host=localhost;Port=5432;Database=shop;Username=me\"",
        ] {
            assert!(lead_to_database(line.lines()), "{line}");
        }
    }

    #[test]
    fn files_programs_variables_and_other_machines_do_not_count() {
        for text in [
            "  database: storage/development.sqlite3",
            "    database: H2",
            "  database: <%= ENV[\"DB\"] %>",
            "  host: db\n  database: shop",
            "        'NAME': BASE_DIR / 'db.sqlite3',",
            "        'NAME': str(BASE_DIR / 'data' / 'db.sqlite3'),",
            "        'NAME': DB_NAME,",
            "        'USERNAME': 'shop',",
            "    {'NAME': 'django.contrib.auth.password_validation.MinimumLengthValidator'},",
            "    url: jdbc:postgresql://db:5432/shop\n  jpa:\n    database: postgresql",
            "    docs: \"Redis: http://localhost:8080\"",
            "    \"Default\": \"Host=db;Database=shop\"",
        ] {
            assert!(!lead_to_database(text.lines()), "{text}");
        }
    }
}
