//! The Python that `run_code` accepts, written for the model that writes the
//! code. Served in the contract (`get_run_code_contract` and the authoring
//! guide's `sandboxed_code` section), with `prompt` ready to paste into an
//! `llm_prompt` step that writes `run_code` code.
//!
//! # !!! RECHECK ON EVERY MONTY BUMP !!!
//!
//! Everything here was checked by running it through `run_code` on the Monty
//! version in [`SUBSET_CHECKED_FOR`]. When Monty is bumped, the build fails
//! (see the assertion below) until someone has:
//!
//! 1. Read Monty's release notes and its subset overview at the new tag:
//!    `docs/limitations/index.md` (and the per-feature pages it links), e.g.
//!    <https://github.com/pydantic/monty/blob/v1.7.0/docs/limitations/index.md>.
//! 2. Run each WORKS / FAILS / DIFFERS claim below and every module in
//!    `AVAILABLE_MODULES` through `run_code` on the new binary, then updated
//!    this file and `AVAILABLE_MODULES` to match what it actually does.
//! 3. Updated `docs/run-code.md` ("What Python is available").
//! 4. Set [`SUBSET_CHECKED_FOR`] to the new version.

use super::AVAILABLE_MODULES;
use super::config::MONTY_VERSION;
use serde_json::{Value, json};

/// The Monty version this file was last checked against
pub const SUBSET_CHECKED_FOR: &str = "1.7.0";

// The loud rule: bumping MONTY_VERSION without rechecking this file fails
// the build. Do not just change the string: do the steps in the module docs.
const _: () = assert!(
    const_str_eq(SUBSET_CHECKED_FOR, MONTY_VERSION),
    "Monty was bumped: the Python subset told to models (contrib/kruxiaflow-monty/src/run_code/subset.rs) \
     was checked on another version. Recheck it on the new version, following the steps at the top \
     of that file, then set SUBSET_CHECKED_FOR to MONTY_VERSION."
);

const fn const_str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Language features that work
const WORKS: &[&str] = &[
    "Functions, nested functions, closures, lambda, default and keyword arguments, *args/**kwargs, type hints",
    "Decorators on functions and on classes",
    "Classes with __init__, instance methods, class variables, __repr__/__str__, __eq__/__hash__, __call__, __getitem__/__setitem__, arithmetic operators",
    "Inheritance from your own classes (single or multiple), isinstance/issubclass",
    "@dataclass with eq= and frozen=, field(default=..., default_factory=...), __post_init__",
    "List, dict and set comprehensions; generator expressions (they build a list)",
    "if/elif/else, for, while, break, continue, match/case, the walrus operator :=",
    "try/except/else/finally, raise, raise ... from ..., catching built-in exception types",
    "f-strings with format specs, str.format(), format()",
    "global and nonlocal",
    "async def / await with asyncio.run, asyncio.gather, asyncio.create_task, asyncio.wait",
    "import x, from x import y, from x import * (for the available modules only)",
];

/// Features that fail, each with what to write instead
const FAILS: &[(&str, &str)] = &[
    ("yield and generator functions", "build and return a list"),
    (
        "del (del x, del d[k])",
        "use d.pop(k), lst.pop(i), or build a new dict/list",
    ),
    (
        "super()",
        "call the base class explicitly: Base.__init__(self, ...), Base.method(self, ...)",
    ),
    (
        "Method decorators: @property, @staticmethod, @classmethod",
        "use plain methods, or module-level functions",
    ),
    (
        "Subclassing built-in types, including Exception and ValueError (no custom exception classes)",
        "raise a built-in exception with a clear message, e.g. raise ValueError('...'), or call fail(message)",
    ),
    (
        "__lt__, __len__ and other dunders not listed as working (sorted() on your own objects fails; __bool__ is ignored, so instances are always truthy)",
        "sort with key=, e.g. sorted(items, key=lambda x: x.total); write explicit methods",
    ),
    ("Metaclasses", "use plain classes"),
    (
        "Function attributes such as fn.__name__ and fn.__doc__",
        "pass names explicitly",
    ),
    (
        "dataclasses.asdict, dataclasses.fields",
        "build the dict by hand: {'x': p.x, 'y': p.y}",
    ),
    (
        "async with, async for, async comprehensions",
        "await inside an ordinary for loop",
    ),
    (
        "except*, PEP 695 type aliases, t-strings",
        "use except, plain assignments, f-strings",
    ),
    ("compile, globals, __import__", "write the code directly"),
    (
        "Files, network and environment: open(), os.getenv, os.environ",
        "take data from the step's inputs and granted capabilities",
    ),
    (
        "Third-party packages, and every module not listed in available_modules (no enum, uuid, logging, io, contextlib, string, struct, operator)",
        "use plain constants, dicts and the listed modules",
    ),
];

/// Behaviour that works but differs from CPython
const DIFFERS: &[&str] = &[
    "Modules implement only part of CPython's API, and a missing name raises AttributeError (e.g. str.format_map is missing)",
    "enumerate, zip and reversed build lists at once instead of iterating lazily; never call them on endless iterators",
    "re is not CPython's regex engine: no bytes patterns, no re.VERBOSE",
    "Only the UTF-8, ASCII, UTF-16 and UTF-32 codecs exist; latin-1 and others raise LookupError",
    "A failing assert gets a pytest-style message: assert 2 == 5 raises AssertionError: assert 2 == 5",
];

/// Monty's own record of every divergence, at the version this file was checked on
fn reference_url() -> String {
    format!(
        "https://github.com/pydantic/monty/blob/v{SUBSET_CHECKED_FOR}/docs/limitations/index.md"
    )
}

/// One block of text to put in the prompt of an LLM that writes `run_code` code
fn prompt_text() -> String {
    let mut text = String::from(
        "Write Python for a restricted sandbox (Pydantic Monty), not full CPython. \
         The value of the last line, if it is an expression, is the result.\n",
    );
    text.push_str(&format!(
        "Importable standard-library modules: {}. Nothing else, and no third-party packages.\n",
        AVAILABLE_MODULES.join(", ")
    ));
    text.push_str("Do NOT use (and what to write instead):\n");
    for (feature, instead) in FAILS {
        text.push_str(&format!("- {feature}: {instead}\n"));
    }
    text.push_str("Also:\n");
    for item in DIFFERS {
        text.push_str(&format!("- {item}\n"));
    }
    text
}

/// The subset, as served in the contract
pub fn python_subset() -> Value {
    json!({
        "checked_for_monty": SUBSET_CHECKED_FOR,
        "works": WORKS,
        "fails": FAILS
            .iter()
            .map(|(feature, instead)| json!({ "feature": feature, "instead": instead }))
            .collect::<Vec<_>>(),
        "differs_from_cpython": DIFFERS,
        "reference": reference_url(),
        "prompt": prompt_text(),
    })
}
