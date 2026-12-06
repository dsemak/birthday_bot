//! Pure domain layer: validation and normalisation of user input, and birthday date rules.
//!
//! No I/O. Every input path goes through these functions, so the rules live in one place.
//! Values with personal data never print their content through `Debug` and have no `Display`.

pub mod date;
pub mod input;
pub mod limits;
pub mod name;
pub mod note;
pub mod template;
mod text;
pub mod username;

pub use date::{parse_date, parse_year, BirthDate, DateError, DayMonth, Feb29Policy};
pub use input::{parse_add_line, InputError};
pub use limits::{BirthdaySource, Limits, QuotaError};
pub use name::{NameError, PersonName};
pub use note::Note;
pub use template::{age_on, Placeholder, Template, TemplateError, TemplateValues};
pub use username::{Username, UsernameError};

/// Invisible characters never allowed in stored text (also checked by the renderer).
pub use text::is_always_invisible;
