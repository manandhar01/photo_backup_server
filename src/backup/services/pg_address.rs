//! The database address as PostgreSQL's own programs take it.

use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use url::Url;

/// Where `pg_dump` reads the password from. Unlike its arguments, a program's environment can't
/// be read by other users of the machine.
const PASSWORD_VARIABLE: &str = "PGPASSWORD";

/// `DATABASE_URL` made fit for `pg_dump`: without the password, which goes separately, and
/// without parameters `pg_dump` refuses. The server's own connection ignores those.
#[derive(Clone, PartialEq)]
pub struct PgAddress {
    url: String,
    password: Option<String>,
}

impl PgAddress {
    /// `None` if this isn't an address the server itself could use.
    pub fn parse(database_url: &str) -> Option<Self> {
        let mut url = Url::parse(database_url).ok()?;
        let mut password = match url.password() {
            Some(password) => {
                let password = percent_decode_str(password)
                    .decode_utf8()
                    .ok()?
                    .into_owned();
                url.set_password(None).ok()?;
                Some(password)
            }
            None => None,
        };

        let mut query = Vec::new();
        for (key, value) in url.query_pairs() {
            if key == "password" {
                password = Some(value.into_owned());
            } else if let Some(name) = known_parameter(&key) {
                // Not `append_pair`: it writes a space as "+", which PostgreSQL takes literally.
                query.push(format!(
                    "{name}={}",
                    utf8_percent_encode(&value, NON_ALPHANUMERIC)
                ));
            }
        }
        url.set_query((!query.is_empty()).then(|| query.join("&")).as_deref());

        Some(Self {
            url: url.into(),
            password,
        })
    }

    /// Points `command` at the database.
    pub fn apply(&self, command: &mut tokio::process::Command) {
        command.arg("--dbname").arg(&self.url);
        if let Some(password) = &self.password {
            command.env(PASSWORD_VARIABLE, password);
        }
    }

    /// `text` with the password blanked out, for logs and messages.
    pub fn redact(&self, text: &str) -> String {
        match self.password.as_deref() {
            Some(password) if !password.is_empty() => text.replace(password, "***"),
            _ => text.to_string(),
        }
    }
}

/// PostgreSQL's name for a parameter of the address, or `None` for one it would refuse. The
/// second names are ones the server's own connection accepts too.
fn known_parameter(key: &str) -> Option<&str> {
    Some(match key {
        "ssl-mode" => "sslmode",
        "ssl-root-cert" | "ssl-ca" => "sslrootcert",
        "ssl-cert" => "sslcert",
        "ssl-key" => "sslkey",
        "host"
        | "hostaddr"
        | "port"
        | "dbname"
        | "user"
        | "options"
        | "application_name"
        | "connect_timeout"
        | "sslmode"
        | "sslrootcert"
        | "sslcert"
        | "sslkey"
        | "sslcrl"
        | "channel_binding"
        | "gssencmode"
        | "target_session_attrs" => key,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(url: &str) -> (String, Option<String>) {
        let address = PgAddress::parse(url).unwrap();
        (address.url, address.password)
    }

    #[test]
    fn drops_the_password_and_unknown_parameters() {
        // The format in env.example.
        assert_eq!(
            parts("postgres://me:p%40ss%2Fw@db.local:5432/photos?schema=public"),
            (
                "postgres://me@db.local:5432/photos".into(),
                Some("p@ss/w".into())
            )
        );
        assert_eq!(
            parts("postgresql://localhost/photos"),
            ("postgresql://localhost/photos".into(), None)
        );
        assert_eq!(
            parts("postgres://me@localhost/photos?password=se%26cret&statement-cache-capacity=5"),
            (
                "postgres://me@localhost/photos".into(),
                Some("se&cret".into())
            )
        );
    }

    #[test]
    fn keeps_what_the_connection_needs() {
        // A secure connection must not become a weaker one.
        assert_eq!(
            parts("postgres://h/db?ssl-mode=verify-full&schema=x&ssl-ca=/a%20b.pem").0,
            "postgres://h/db?sslmode=verify%2Dfull&sslrootcert=%2Fa%20b%2Epem"
        );
        assert_eq!(
            parts("postgres:///db?host=/var/run/postgresql").0,
            "postgres:///db?host=%2Fvar%2Frun%2Fpostgresql"
        );
    }

    #[test]
    fn blanks_the_password_out() {
        let address = PgAddress::parse("postgres://me:hunter22@h/db").unwrap();
        assert_eq!(address.redact("bad: me:hunter22@h"), "bad: me:***@h");
        let empty = PgAddress::parse("postgres://me:@h/db").unwrap();
        assert_eq!(empty.redact("same"), "same");
        assert!(PgAddress::parse("not an address").is_none());
    }
}
