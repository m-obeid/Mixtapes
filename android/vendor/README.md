gst-plugin-reqwest 0.15.4 from crates.io, patched for Mixtapes on Android.
Each change is marked with a "Mixtapes:" comment in src/reqwesthttpsrc/imp.rs:
- a repeated seek after a flush requests again instead of failing with "Don't have a response"
- every request carries a Range header (googlevideo throttles unranged ones, #193)
- later requests go to the redirect target
- a dropped or early-ended connection resumes with a new range request from the current offset, up to 3 times in a row (souphttpsrc does the same)
