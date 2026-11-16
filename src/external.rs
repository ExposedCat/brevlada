use adw::prelude::*;
use gtk::{gio, glib};

#[derive(Debug, Default)]
pub struct Request {
    pub to: String,
    pub cc: String,
    pub subject: String,
    pub body: String,
    pub files: Vec<gio::File>,
}

fn decode(value: &str) -> Result<String, String> {
    glib::uri_unescape_string(value, None::<&str>)
        .map(|value| value.to_string())
        .ok_or_else(|| "Invalid escape in email request".into())
}

impl Request {
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut request = Self::default();
        for arg in args {
            if arg
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("mailto:"))
            {
                let (to, query) = arg[7..].split_once('?').unwrap_or((&arg[7..], ""));
                request.to = decode(to)?;
                for field in query.split('&').filter(|field| !field.is_empty()) {
                    let (key, value) = field.split_once('=').unwrap_or((field, ""));
                    let value = decode(value)?;
                    match decode(key)?.to_ascii_lowercase().as_str() {
                        "to" => {
                            if !request.to.is_empty() {
                                request.to.push(',');
                            }
                            request.to.push_str(&value);
                        }
                        "cc" => request.cc = value,
                        "subject" => request.subject = value,
                        "body" => request.body = value,
                        "attachment" | "attach" => request.file(&value)?,
                        "bcc" if !value.is_empty() => {
                            return Err("Brevlada does not support BCC requests yet".into());
                        }
                        _ => {}
                    }
                }
            } else {
                request.file(arg)?;
            }
        }
        if [&request.to, &request.cc, &request.subject]
            .iter()
            .any(|field| field.contains(['\r', '\n', '\0']))
        {
            return Err("Email headers cannot contain line breaks".into());
        }
        Ok(request)
    }

    fn file(&mut self, value: &str) -> Result<(), String> {
        let file = gio::File::for_commandline_arg(value);
        if file.path().is_none() {
            return Err("Email attachments must be local files".into());
        }
        self.files.push(file);
        Ok(())
    }
}

pub fn dispatch(app: &adw::Application, args: &[String]) {
    app.activate();
    if !args.is_empty() {
        app.activate_action("compose-external", Some(&args.to_variant()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_addresses_and_decodes_mail_fields_and_attachments() {
        let request = Request::parse(&["mailto:a+tag@example.com?cc=b%40example.com&subject=A%20PDF&body=Hello%0Aworld&attachment=file%3A%2F%2F%2Ftmp%2Fa%20b.pdf".into()]).unwrap();
        assert_eq!(request.to, "a+tag@example.com");
        assert_eq!(request.cc, "b@example.com");
        assert_eq!(request.subject, "A PDF");
        assert_eq!(request.body, "Hello\nworld");
        assert_eq!(
            request.files[0].path().unwrap(),
            std::path::Path::new("/tmp/a b.pdf")
        );
        assert!(Request::parse(&["mailto:a@example.com?subject=bad%0D%0Aheader".into()]).is_err());
        assert!(Request::parse(&["mailto:?attachment=https://example.com/file".into()]).is_err());
    }
}
