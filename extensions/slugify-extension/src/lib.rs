use amphi_sdk::prelude::*;

amphi_function!(slugify_abi, pub fn slugify(value: Text) -> Text {
    Ok(value.to_lowercase().split_whitespace().collect::<Vec<_>>().join("-"))
});

amphi_function!(reject_abi, pub fn reject(_value: Int8) -> Int8 {
    Err(Error::new("22023", "slugify extension rejected the value"))
});

amphi_extension!(functions = [slugify_abi::DEFINITION, reject_abi::DEFINITION]);
