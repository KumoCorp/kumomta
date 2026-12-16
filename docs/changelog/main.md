# Unreleased Changes in The Mainline

## Breaking Changes

## Other Changes and Enhancements

## Fixes

 * The community shaping rules for Gmail were attached to a `gmail`
   provider that has no `match` rules, so they never applied. They are now
   attached to the `google` provider defined in `policy-extras/shaping.toml`.
   **Note**: This will cause rules in the community shaping file to fire that
   did not fire previously.
