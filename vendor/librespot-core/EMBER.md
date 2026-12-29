librespot-core 0.8.0 (MIT, https://github.com/librespot-org/librespot), with three changes:

- `session.rs`: an account without Premium no longer ends the whole program. Ember checks the
  account type itself after connecting.
- The build script is off (`build = false`): it only stamped git details, and stopped building
  against newer `vergen`.
- No `librespot-oauth`: Ember signs in itself.
