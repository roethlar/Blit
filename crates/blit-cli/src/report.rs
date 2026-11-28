//! How a command's error is said on standard error: the report
//! `color_eyre` writes — the message and its causes, where it was raised —
//! with each message shown as every text for people is
//! (names-raw-on-terminal). An error names files — a move's refusal names
//! those that did not land, a daemon's refusal the path it refused — and
//! such a name held escape sequences, carriage returns and line breaks that
//! reached the terminal as they were.
//!
//! Only what is said changes. The error itself, and its words as the run's
//! record keeps them (`{:#}`), are what they were.

use std::error::Error;
use std::fmt;

/// Install the report for this process: panics as `color_eyre` reports
/// them, errors as above — coloured by the one rule for every colour blit
/// prints (color-rules-two, [`crate::style::Palette::for_stderr`]), and
/// plain where it says none.
pub(crate) fn install() -> eyre::Result<()> {
    let (panic_hook, eyre_hook) = color_eyre::config::HookBuilder::default()
        .theme(theme(crate::style::Palette::for_stderr().is_enabled()))
        .into_hooks();
    panic_hook.install();
    let report = eyre_hook.into_eyre_hook();
    eyre::set_hook(Box::new(move |error| {
        Box::new(Said {
            inner: report(error),
        })
    }))?;
    Ok(())
}

/// The report's colours: `color_eyre`'s own, or none.
fn theme(colour: bool) -> color_eyre::config::Theme {
    if colour {
        color_eyre::config::Theme::dark()
    } else {
        color_eyre::config::Theme::new()
    }
}

/// `color_eyre`'s handler, given each message of the chain as people are
/// shown it.
struct Said {
    inner: Box<dyn eyre::EyreHandler>,
}

impl eyre::EyreHandler for Said {
    fn debug(&self, error: &(dyn Error + 'static), f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if f.alternate() {
            return self.inner.debug(error, f);
        }
        self.inner.debug(&shown_chain(error), f)
    }

    fn display(&self, error: &(dyn Error + 'static), f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.display(error, f)
    }

    fn track_caller(&mut self, location: &'static std::panic::Location<'static>) {
        self.inner.track_caller(location);
    }
}

/// One message of an error's chain, as people are shown it.
#[derive(Debug)]
struct Shown {
    message: String,
    source: Option<Box<Shown>>,
}

impl fmt::Display for Shown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for Shown {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn Error + 'static))
    }
}

fn shown_chain(error: &(dyn Error + 'static)) -> Shown {
    let mut messages: Vec<String> = eyre::Chain::new(error)
        .map(|cause| blit_core::shown::text(&cause.to_string()))
        .collect();
    let mut shown = Shown {
        message: messages.pop().unwrap_or_default(),
        source: None,
    };
    while let Some(message) = messages.pop() {
        shown = Shown {
            message,
            source: Some(Box::new(shown)),
        };
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The report as `main` prints it, made by a `Said` around the handler
    /// `install` would set.
    fn said(error: &eyre::Report) -> String {
        struct Printed<'a>(&'a Said, &'a (dyn Error + 'static));
        impl fmt::Debug for Printed<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                eyre::EyreHandler::debug(self.0, self.1, f)
            }
        }
        let (_, eyre_hook) = color_eyre::config::HookBuilder::default()
            .theme(color_eyre::config::Theme::new())
            .into_hooks();
        let cause: &(dyn Error + 'static) = &**error;
        let handler = Said {
            inner: eyre_hook.into_eyre_hook()(cause),
        };
        format!("{:?}", Printed(&handler, cause))
    }

    /// names-raw-on-terminal: a name in an error, and in each of its
    /// causes, reaches standard error with no byte a terminal obeys; the
    /// error's own words are kept.
    #[test]
    fn an_error_naming_a_hostile_file_says_it_without_a_control_byte() {
        let error = eyre::eyre!("cannot open t\u{1b}]0;PWNED\u{7}x\ny")
            .wrap_err("refusing to remove source s: first 1: c\rd\u{8}e: denied");
        let printed = said(&error);
        assert!(
            printed.contains(r"refusing to remove source s: first 1: c\rd\u{8}e: denied"),
            "{printed}"
        );
        assert!(
            printed.contains(r"cannot open t\u{1b}]0;PWNED\u{7}x\ny"),
            "{printed}"
        );
        assert!(
            !printed
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != ' '),
            "{printed:?}"
        );
        // What the record keeps is the error's own text.
        assert!(format!("{error:#}").contains("t\u{1b}]0;PWNED\u{7}x\ny"));
    }
}
