//! `lcms::lcms2` — an API shim shaped like the `lcms2` crate 6.3.0
//! (`kornelski/rust-lcms2`) and the `lcms2-sys` types it re-exports, for
//! easy migrations.
//!
//! Swap `use lcms2::...` for `use lcms::lcms2::...` — same constructors,
//! same typed `transform_pixels(&[I], &mut [O])`, same `Tag<'a>`/`*Ref`
//! borrow model. Underneath is the pure-Rust port (`forbid(unsafe_code)`);
//! no C library.
//!
//! The `lcms2` crate's own test suite, extracted with MIT credit, lives
//! in `tests/lcms2_crate/`; `tests/lcms2_shim_c_parity.rs` checks the
//! shim's transforms and profile queries against Little CMS 2.20.
//!
//! ## Coverage
//!
//! 563 of the 571 public API items of `lcms2` 6.3.0 (with the `lcms2-sys`
//! types it re-exports) exist under the same paths, and 126 of 139 checked
//! function signatures are identical. The rest, and the reasons, are listed
//! in `docs/public-api/lcms2-comparison.md`; `just lcms2-api-probe`
//! remeasures.
//!
//! ## Threading / `Send` / `Sync`
//!
//! Every public type in this module is `Send` + `Sync` — see the
//! `sync_audit` test in `tests/lcms2_compat.rs`. That is **stronger**
//! than the `lcms2` crate's model: their `Transform` is `unsafe impl
//! Send` over a C handle whose `_cmsCACHE` is mutable, so `&Transform`
//! shared across threads would race. Ours wraps `Mutex<xform::Transform>`
//! — `transform_pixels(&self)` locks the cache, so a shared `Transform`
//! is genuinely safe.
//!
//! Where the Rust port can be *more* free than C's thread model:
//!
//! * **Frozen profiles need no locks.** `Profile::freeze()` (called
//!   automatically at every constructor here) materializes all lazy tags
//!   up front — a frozen `IccProfile` is fully immutable, so `&Profile`
//!   reads (`read_tag`, `info`, `has_tag`) are `Sync`-safe with zero
//!   synchronization. C's `cmsReadTag` lazily mutates the profile —
//!   `&` reads are *not* thread-safe there.
//! * **`api::Plan` is `Sync` + `Arc`-shareable.** The immutable
//!   linked+optimized transform (CLUT tables, eval fns) — build once,
//!   share across threads with no copy. C's transform has mutable cache
//!   baked in; sharing requires a `cmsDoTransform` per-thread copy.
//! * **`api::Scratch` is `Send` per-call.** ~64 B of warm-transform
//!   cache — allocate per request (or `thread_local`), no lock, no
//!   sharing. The `Mutex` in this shim exists only because the lcms2
//!   API forces `&self` `transform_pixels`; `api::Plan::apply`
//!   passes scratch explicitly and needs none.
//! * **`apply_par` splits without pipeline clones.** Pixel-independent
//!   rows apply in parallel with per-chunk scratch — the old C model
//!   deep-cloned the whole transform per thread.
//!
//! Intentional omissions:
//! * `transform_pixels_uninit` — returning `&mut [O]` over `MaybeUninit`
//!   needs `unsafe` here.
//! * `as_ptr`/`from_ptr`/`Tag::new`/C plugin and callback hooks — no
//!   raw-handle FFI layer exists in a pure-Rust port.
//!
//! ```no_run
//! use lcms::lcms2::*;
//! let srgb = Profile::new_srgb();
//! let t: Transform<[u8; 3], [u8; 3]> =
//!     Transform::new(&srgb, PixelFormat::RGB_8, &srgb, PixelFormat::RGB_8, Intent::Perceptual).unwrap();
//! let mut dst = [[0u8; 3]];
//! t.transform_pixels(&[[255, 0, 0]], &mut dst);
//! ```

use crate::tagtypes::{TagObject, VcgtData};
use crate::{profile as prof, types, virt, xform};
use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::Mutex;

pub use std::ffi::c_char;

// -- errors ---------------------------------------------------------------

/// `Error` — the lcms2-crate error enum (matches their `error.rs` —
/// `ObjectCreationError`/`MissingData`/`InvalidString`, not a code struct).
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum Error {
    /// Object creation failed (wrong input params usually).
    ObjectCreationError,
    /// Requested data is empty or missing.
    MissingData,
    /// String has unsupported chars or is too long.
    InvalidString,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match *self {
            Error::ObjectCreationError =>
                "Could not create the object.\nThe reason is not known, but it's usually caused by wrong input parameters.",
            Error::InvalidString =>
                "String is not valid. Contains unsupported characters or is too long.",
            Error::MissingData =>
                "Requested data is empty or does not exist.",
        })
    }
}
impl std::error::Error for Error {}

/// `LCMSResult` — the lcms2-crate result alias.
pub type LCMSResult<T> = Result<T, Error>;

/// The richer error with the real `signal_error` message — kept for callers
/// that want the id/text; the lcms2-crate `Error` enum is the compat surface.
#[derive(Debug, Clone)]
pub struct LcmsError {
    pub id: i32,
    pub message: String,
}
impl fmt::Display for LcmsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "lcms error 0x{:x}: {}", self.id, self.message)
    }
}
impl std::error::Error for LcmsError {}

fn last_or(fallback_id: i32, fallback: &str) -> Error {
    // record the detail for LcmsError consumers, but return the
    // lcms2-crate enum variant.
    let _ = crate::err::take_last_error();
    let _ = (fallback_id, fallback);
    Error::ObjectCreationError
}

// -- context markers -------------------------------------------------------

/// `GlobalContext` — the lcms2-crate global-context marker (our `None`).
#[derive(Clone, Copy, Debug, Default)]
pub struct GlobalContext;
impl GlobalContext {
    /// The global context.
    pub fn new() -> Self {
        GlobalContext
    }
}
impl AsRef<GlobalContext> for GlobalContext {
    fn as_ref(&self) -> &Self {
        self
    }
}
/// `ThreadContext` — the lcms2-crate thread context. Profiles and
/// transforms made with it carry a copy of its state (adaptation state,
/// alarm codes) taken when they are created.
pub struct ThreadContext(pub(crate) crate::context::Context);
impl Clone for ThreadContext {
    fn clone(&self) -> Self {
        ThreadContext(self.0.clone())
    }
}
impl AsRef<ThreadContext> for ThreadContext {
    fn as_ref(&self) -> &Self {
        self
    }
}
impl fmt::Debug for ThreadContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadContext")
            .field("adaptation_state", &self.adaptation_state())
            .finish_non_exhaustive()
    }
}

mod sealed {
    /// The lcms2 crate's context bound: `GlobalContext` or `ThreadContext`.
    pub trait Context {
        /// The port context a profile or transform made here carries.
        fn port_context(&self) -> Option<crate::context::Context>;
    }
}
impl sealed::Context for GlobalContext {
    fn port_context(&self) -> Option<crate::context::Context> {
        None
    }
}
impl sealed::Context for ThreadContext {
    fn port_context(&self) -> Option<crate::context::Context> {
        Some(self.0.clone())
    }
}

impl ThreadContext {
    /// `ThreadContext::new` — a fresh context.
    pub fn new() -> Self {
        ThreadContext(crate::context::Context::default())
    }
    /// `unregister_plugins` — clear plugin state (context-local no-op here;
    /// plugin registries live on the global context).
    pub fn unregister_plugins(&mut self) {}
    /// `cmsGetContextUserData` — always null: the port keeps no user data.
    pub fn user_data(&self) -> *mut std::ffi::c_void {
        std::ptr::null_mut()
    }
    /// `cmsGetSupportedIntentsTHR` — the built-in intents and C's
    /// descriptions of them (`DefaultIntents` in `cmscnvrt.c`).
    pub fn supported_intents(&self) -> std::collections::HashMap<Intent, &'static std::ffi::CStr> {
        std::collections::HashMap::from([
            (Intent::Perceptual, c"Perceptual"),
            (Intent::RelativeColorimetric, c"Relative colorimetric"),
            (Intent::Saturation, c"Saturation"),
            (Intent::AbsoluteColorimetric, c"Absolute colorimetric"),
            (
                Intent::PreserveKOnlyPerceptual,
                c"Perceptual preserving black ink",
            ),
            (
                Intent::PreserveKOnlyRelativeColorimetric,
                c"Relative colorimetric preserving black ink",
            ),
            (
                Intent::PreserveKOnlySaturation,
                c"Saturation preserving black ink",
            ),
            (
                Intent::PreserveKPlanePerceptual,
                c"Perceptual preserving black plane",
            ),
            (
                Intent::PreserveKPlaneRelativeColorimetric,
                c"Relative colorimetric preserving black plane",
            ),
            (
                Intent::PreserveKPlaneSaturation,
                c"Saturation preserving black plane",
            ),
        ])
    }
}
impl Default for ThreadContext {
    fn default() -> Self {
        Self::new()
    }
}

// -- flags / intents --------------------------------------------------------

/// `Flags` — the lcms2-crate cache/flags wrapper (`Flags(0)` = none).
/// The `F` parameter carries the cache marker (`AllowCache`/`DisallowCache`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flags<F = AllowCache>(pub u32, pub F);
/// Concrete `Default` — `Flags::default()` resolves to `Flags<AllowCache>`
/// (a generic impl would leave `F` uninferable on a bare `Flags::default()`).
impl Default for Flags<AllowCache> {
    fn default() -> Self {
        Flags(0, AllowCache)
    }
}
/// `AllowCache` / `DisallowCache` — the lcms2-crate cache markers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllowCache;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisallowCache;

impl Flags<AllowCache> {
    pub const NONE: Flags = Flags(0, AllowCache);
    pub const NO_OPTIMIZE: Flags = Flags(crate::types::FLAGS_NOOPTIMIZE, AllowCache);
    pub const NULL_TRANSFORM: Flags = Flags(crate::types::FLAGS_NULLTRANSFORM, AllowCache);
    pub const GAMUT_CHECK: Flags = Flags(crate::types::FLAGS_GAMUTCHECK, AllowCache);
    pub const SOFT_PROOFING: Flags = Flags(crate::types::FLAGS_SOFTPROOFING, AllowCache);
    pub const BLACKPOINT_COMPENSATION: Flags =
        Flags(crate::types::FLAGS_BLACKPOINTCOMPENSATION, AllowCache);
    pub const HIGHRES_PRECALC: Flags = Flags(crate::types::FLAGS_HIGHRESPRECALC, AllowCache);
    pub const LOWRES_PRECALC: Flags = Flags(crate::types::FLAGS_LOWRESPRECALC, AllowCache);
    pub const COPY_ALPHA: Flags = Flags(crate::types::FLAGS_COPY_ALPHA, AllowCache);
    pub const CLUT_PRE_LINEARIZATION: Flags =
        Flags(crate::types::FLAGS_CLUT_PRE_LINEARIZATION, AllowCache);
    pub const CLUT_POST_LINEARIZATION: Flags =
        Flags(crate::types::FLAGS_CLUT_POST_LINEARIZATION, AllowCache);
    pub const DEVICELINK_8BITS: Flags = Flags(crate::types::FLAGS_8BITS_DEVICELINK, AllowCache);
    pub const GUESS_DEVICE_CLASS: Flags = Flags(crate::types::FLAGS_GUESSDEVICECLASS, AllowCache);
    pub const KEEP_SEQUENCE: Flags = Flags(crate::types::FLAGS_KEEP_SEQUENCE, AllowCache);
    pub const NO_WHITE_ON_WHITE_FIXUP: Flags =
        Flags(crate::types::FLAGS_NOWHITEONWHITEFIXUP, AllowCache);
    pub const NO_NEGATIVES: Flags = Flags(crate::types::FLAGS_NONEGATIVES, AllowCache);
    pub const NO_DEFAULT_RESOURCE_DEF: Flags =
        Flags(crate::types::FLAGS_NODEFAULTRESOURCEDEF, AllowCache);
    pub const FORCE_CLUT: Flags = Flags(crate::types::FLAGS_FORCE_CLUT, AllowCache);
}
impl Flags<DisallowCache> {
    pub const NO_CACHE: Flags<DisallowCache> = Flags(crate::types::FLAGS_NOCACHE, DisallowCache);
}
impl core::ops::BitOr for Flags<AllowCache> {
    type Output = Flags<AllowCache>;
    fn bitor(self, rhs: Flags<AllowCache>) -> Flags<AllowCache> {
        Flags(self.0 | rhs.0, AllowCache)
    }
}
impl core::ops::BitOr<Flags<AllowCache>> for Flags<DisallowCache> {
    type Output = Flags<DisallowCache>;
    fn bitor(self, rhs: Flags<AllowCache>) -> Flags<DisallowCache> {
        Flags(self.0 | rhs.0, DisallowCache)
    }
}
impl core::ops::BitOr<Flags<DisallowCache>> for Flags<AllowCache> {
    type Output = Flags<DisallowCache>;
    fn bitor(self, rhs: Flags<DisallowCache>) -> Flags<DisallowCache> {
        Flags(self.0 | rhs.0, DisallowCache)
    }
}
impl<F> Flags<F> {
    /// Whether any bit of `flag` is set; `flag` may carry either cache marker.
    pub fn has<G>(&self, flag: Flags<G>) -> bool {
        self.0 & flag.0 != 0
    }
    pub(crate) fn allow_cache(&self) -> Flags {
        Flags(self.0, AllowCache)
    }
}

/// `Intent` — the rendering intents of `lcms2-sys` `Intent`: the four ICC
/// intents and Little CMS's black-preserving intents (10..=15).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Intent {
    #[default]
    Perceptual = 0,
    RelativeColorimetric = 1,
    Saturation = 2,
    AbsoluteColorimetric = 3,
    PreserveKOnlyPerceptual = 10,
    PreserveKOnlyRelativeColorimetric = 11,
    PreserveKOnlySaturation = 12,
    PreserveKPlanePerceptual = 13,
    PreserveKPlaneRelativeColorimetric = 14,
    PreserveKPlaneSaturation = 15,
}
impl Intent {
    /// The intent for a raw code, `None` for codes Little CMS doesn't define.
    pub fn from_u32(v: u32) -> Option<Self> {
        Some(match v {
            0 => Intent::Perceptual,
            1 => Intent::RelativeColorimetric,
            2 => Intent::Saturation,
            3 => Intent::AbsoluteColorimetric,
            10 => Intent::PreserveKOnlyPerceptual,
            11 => Intent::PreserveKOnlyRelativeColorimetric,
            12 => Intent::PreserveKOnlySaturation,
            13 => Intent::PreserveKPlanePerceptual,
            14 => Intent::PreserveKPlaneRelativeColorimetric,
            15 => Intent::PreserveKPlaneSaturation,
            _ => return None,
        })
    }
}
/// Unknown codes map to the default intent, `Perceptual`, as the lcms2
/// crate does for header fields (`try_into().unwrap_or_default()`).
impl From<u32> for Intent {
    fn from(v: u32) -> Self {
        Intent::from_u32(v).unwrap_or_default()
    }
}

// -- pixel formats ----------------------------------------------------------

/// `PixelFormat` — the lcms2-crate packed-format descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelFormat(pub u32);
#[allow(
    non_upper_case_globals,
    reason = "lcms2-sys spellings (`Lab_8`, `YCbCr_16`), for drop-in compatibility"
)]
impl PixelFormat {
    // The `TYPE_*` constants of `lcms2.h`, under the names and values of
    // `lcms2-sys` 4.2.0 `PixelFormat` (the type the lcms2 crate re-exports).
    pub const GRAY_8: PixelFormat = PixelFormat(196617);
    pub const GRAY_8_REV: PixelFormat = PixelFormat(204809);
    pub const GRAY_16: PixelFormat = PixelFormat(196618);
    pub const GRAY_16_REV: PixelFormat = PixelFormat(204810);
    pub const GRAY_16_SE: PixelFormat = PixelFormat(198666);
    pub const GRAYA_8: PixelFormat = PixelFormat(196745);
    pub const GRAYA_16: PixelFormat = PixelFormat(196746);
    pub const GRAYA_16_SE: PixelFormat = PixelFormat(198794);
    pub const GRAYA_8_PLANAR: PixelFormat = PixelFormat(200841);
    pub const GRAYA_16_PLANAR: PixelFormat = PixelFormat(200842);
    pub const RGB_8: PixelFormat = PixelFormat(262169);
    pub const RGB_8_PLANAR: PixelFormat = PixelFormat(266265);
    pub const BGR_8: PixelFormat = PixelFormat(263193);
    pub const BGR_8_PLANAR: PixelFormat = PixelFormat(267289);
    pub const RGB_16: PixelFormat = PixelFormat(262170);
    pub const RGB_16_PLANAR: PixelFormat = PixelFormat(266266);
    pub const RGB_16_SE: PixelFormat = PixelFormat(264218);
    pub const BGR_16: PixelFormat = PixelFormat(263194);
    pub const BGR_16_PLANAR: PixelFormat = PixelFormat(267290);
    pub const BGR_16_SE: PixelFormat = PixelFormat(265242);
    pub const RGBA_8: PixelFormat = PixelFormat(262297);
    pub const RGBA_8_PLANAR: PixelFormat = PixelFormat(266393);
    pub const RGBA_16: PixelFormat = PixelFormat(262298);
    pub const RGBA_16_PLANAR: PixelFormat = PixelFormat(266394);
    pub const RGBA_16_SE: PixelFormat = PixelFormat(264346);
    pub const ARGB_8: PixelFormat = PixelFormat(278681);
    pub const ARGB_8_PLANAR: PixelFormat = PixelFormat(282777);
    pub const ARGB_16: PixelFormat = PixelFormat(278682);
    pub const ABGR_8: PixelFormat = PixelFormat(263321);
    pub const ABGR_8_PLANAR: PixelFormat = PixelFormat(267417);
    pub const ABGR_16: PixelFormat = PixelFormat(263322);
    pub const ABGR_16_PLANAR: PixelFormat = PixelFormat(267418);
    pub const ABGR_16_SE: PixelFormat = PixelFormat(265370);
    pub const BGRA_8: PixelFormat = PixelFormat(279705);
    pub const BGRA_8_PLANAR: PixelFormat = PixelFormat(283801);
    pub const BGRA_16: PixelFormat = PixelFormat(279706);
    pub const BGRA_16_SE: PixelFormat = PixelFormat(281754);
    pub const CMY_8: PixelFormat = PixelFormat(327705);
    pub const CMY_8_PLANAR: PixelFormat = PixelFormat(331801);
    pub const CMY_16: PixelFormat = PixelFormat(327706);
    pub const CMY_16_PLANAR: PixelFormat = PixelFormat(331802);
    pub const CMY_16_SE: PixelFormat = PixelFormat(329754);
    pub const CMYK_8: PixelFormat = PixelFormat(393249);
    pub const CMYKA_8: PixelFormat = PixelFormat(393377);
    pub const CMYK_8_REV: PixelFormat = PixelFormat(401441);
    pub const CMYK_8_PLANAR: PixelFormat = PixelFormat(397345);
    pub const CMYK_16: PixelFormat = PixelFormat(393250);
    pub const CMYK_16_REV: PixelFormat = PixelFormat(401442);
    pub const CMYK_16_PLANAR: PixelFormat = PixelFormat(397346);
    pub const CMYK_16_SE: PixelFormat = PixelFormat(395298);
    pub const KYMC_8: PixelFormat = PixelFormat(394273);
    pub const KYMC_16: PixelFormat = PixelFormat(394274);
    pub const KYMC_16_SE: PixelFormat = PixelFormat(396322);
    pub const KCMY_8: PixelFormat = PixelFormat(409633);
    pub const KCMY_8_REV: PixelFormat = PixelFormat(417825);
    pub const KCMY_16: PixelFormat = PixelFormat(409634);
    pub const KCMY_16_REV: PixelFormat = PixelFormat(417826);
    pub const KCMY_16_SE: PixelFormat = PixelFormat(411682);
    pub const CMYK5_8: PixelFormat = PixelFormat(1245225);
    pub const CMYK5_16: PixelFormat = PixelFormat(1245226);
    pub const CMYK5_16_SE: PixelFormat = PixelFormat(1247274);
    pub const KYMC5_8: PixelFormat = PixelFormat(1246249);
    pub const KYMC5_16: PixelFormat = PixelFormat(1246250);
    pub const KYMC5_16_SE: PixelFormat = PixelFormat(1248298);
    pub const CMYK6_8: PixelFormat = PixelFormat(1310769);
    pub const CMYK6_8_PLANAR: PixelFormat = PixelFormat(1314865);
    pub const CMYK6_16: PixelFormat = PixelFormat(1310770);
    pub const CMYK6_16_PLANAR: PixelFormat = PixelFormat(1314866);
    pub const CMYK6_16_SE: PixelFormat = PixelFormat(1312818);
    pub const CMYK7_8: PixelFormat = PixelFormat(1376313);
    pub const CMYK7_16: PixelFormat = PixelFormat(1376314);
    pub const CMYK7_16_SE: PixelFormat = PixelFormat(1378362);
    pub const KYMC7_8: PixelFormat = PixelFormat(1377337);
    pub const KYMC7_16: PixelFormat = PixelFormat(1377338);
    pub const KYMC7_16_SE: PixelFormat = PixelFormat(1379386);
    pub const CMYK8_8: PixelFormat = PixelFormat(1441857);
    pub const CMYK8_16: PixelFormat = PixelFormat(1441858);
    pub const CMYK8_16_SE: PixelFormat = PixelFormat(1443906);
    pub const KYMC8_8: PixelFormat = PixelFormat(1442881);
    pub const KYMC8_16: PixelFormat = PixelFormat(1442882);
    pub const KYMC8_16_SE: PixelFormat = PixelFormat(1444930);
    pub const CMYK9_8: PixelFormat = PixelFormat(1507401);
    pub const CMYK9_16: PixelFormat = PixelFormat(1507402);
    pub const CMYK9_16_SE: PixelFormat = PixelFormat(1509450);
    pub const KYMC9_8: PixelFormat = PixelFormat(1508425);
    pub const KYMC9_16: PixelFormat = PixelFormat(1508426);
    pub const KYMC9_16_SE: PixelFormat = PixelFormat(1510474);
    pub const CMYK10_8: PixelFormat = PixelFormat(1572945);
    pub const CMYK10_16: PixelFormat = PixelFormat(1572946);
    pub const CMYK10_16_SE: PixelFormat = PixelFormat(1574994);
    pub const KYMC10_8: PixelFormat = PixelFormat(1573969);
    pub const KYMC10_16: PixelFormat = PixelFormat(1573970);
    pub const KYMC10_16_SE: PixelFormat = PixelFormat(1576018);
    pub const CMYK11_8: PixelFormat = PixelFormat(1638489);
    pub const CMYK11_16: PixelFormat = PixelFormat(1638490);
    pub const CMYK11_16_SE: PixelFormat = PixelFormat(1640538);
    pub const KYMC11_8: PixelFormat = PixelFormat(1639513);
    pub const KYMC11_16: PixelFormat = PixelFormat(1639514);
    pub const KYMC11_16_SE: PixelFormat = PixelFormat(1641562);
    pub const CMYK12_8: PixelFormat = PixelFormat(1704033);
    pub const CMYK12_16: PixelFormat = PixelFormat(1704034);
    pub const CMYK12_16_SE: PixelFormat = PixelFormat(1706082);
    pub const KYMC12_8: PixelFormat = PixelFormat(1705057);
    pub const KYMC12_16: PixelFormat = PixelFormat(1705058);
    pub const KYMC12_16_SE: PixelFormat = PixelFormat(1707106);
    pub const XYZ_16: PixelFormat = PixelFormat(589850);
    pub const Lab_8: PixelFormat = PixelFormat(655385);
    pub const LabV2_8: PixelFormat = PixelFormat(1966105);
    pub const ALab_8: PixelFormat = PixelFormat(671897);
    pub const ALabV2_8: PixelFormat = PixelFormat(1982617);
    pub const Lab_16: PixelFormat = PixelFormat(655386);
    pub const LabV2_16: PixelFormat = PixelFormat(1966106);
    pub const Yxy_16: PixelFormat = PixelFormat(917530);
    pub const YCbCr_8: PixelFormat = PixelFormat(458777);
    pub const YCbCr_8_PLANAR: PixelFormat = PixelFormat(462873);
    pub const YCbCr_16: PixelFormat = PixelFormat(458778);
    pub const YCbCr_16_PLANAR: PixelFormat = PixelFormat(462874);
    pub const YCbCr_16_SE: PixelFormat = PixelFormat(460826);
    pub const YUV_8: PixelFormat = PixelFormat(524313);
    pub const YUV_8_PLANAR: PixelFormat = PixelFormat(528409);
    pub const YUV_16: PixelFormat = PixelFormat(524314);
    pub const YUV_16_PLANAR: PixelFormat = PixelFormat(528410);
    pub const YUV_16_SE: PixelFormat = PixelFormat(526362);
    pub const HLS_8: PixelFormat = PixelFormat(851993);
    pub const HLS_8_PLANAR: PixelFormat = PixelFormat(856089);
    pub const HLS_16: PixelFormat = PixelFormat(851994);
    pub const HLS_16_PLANAR: PixelFormat = PixelFormat(856090);
    pub const HLS_16_SE: PixelFormat = PixelFormat(854042);
    pub const HSV_8: PixelFormat = PixelFormat(786457);
    pub const HSV_8_PLANAR: PixelFormat = PixelFormat(790553);
    pub const HSV_16: PixelFormat = PixelFormat(786458);
    pub const HSV_16_PLANAR: PixelFormat = PixelFormat(790554);
    pub const HSV_16_SE: PixelFormat = PixelFormat(788506);
    pub const NAMED_COLOR_INDEX: PixelFormat = PixelFormat(10);
    pub const XYZ_FLT: PixelFormat = PixelFormat(4784156);
    pub const Lab_FLT: PixelFormat = PixelFormat(4849692);
    pub const LabA_FLT: PixelFormat = PixelFormat(4849820);
    pub const GRAY_FLT: PixelFormat = PixelFormat(4390924);
    pub const RGB_FLT: PixelFormat = PixelFormat(4456476);
    pub const RGBA_FLT: PixelFormat = PixelFormat(4456604);
    pub const ARGB_FLT: PixelFormat = PixelFormat(4472988);
    pub const BGR_FLT: PixelFormat = PixelFormat(4457500);
    pub const BGRA_FLT: PixelFormat = PixelFormat(4474012);
    pub const CMYK_FLT: PixelFormat = PixelFormat(4587556);
    pub const XYZ_DBL: PixelFormat = PixelFormat(4784152);
    pub const Lab_DBL: PixelFormat = PixelFormat(4849688);
    pub const GRAY_DBL: PixelFormat = PixelFormat(4390920);
    pub const RGB_DBL: PixelFormat = PixelFormat(4456472);
    pub const BGR_DBL: PixelFormat = PixelFormat(4457496);
    pub const CMYK_DBL: PixelFormat = PixelFormat(4587552);
    pub const GRAY_HALF_FLT: PixelFormat = PixelFormat(4390922);
    pub const RGB_HALF_FLT: PixelFormat = PixelFormat(4456474);
    pub const RGBA_HALF_FLT: PixelFormat = PixelFormat(4456602);
    pub const CMYK_HALF_FLT: PixelFormat = PixelFormat(4587554);
    pub const ARGB_HALF_FLT: PixelFormat = PixelFormat(4472986);
    pub const BGR_HALF_FLT: PixelFormat = PixelFormat(4457498);
    pub const BGRA_HALF_FLT: PixelFormat = PixelFormat(4474010);
    // Shim-only spellings kept for existing callers (`lcms2-sys` writes `Lab_*`;
    // C has no `TYPE_RGBA_DBL`).
    pub const LAB_8: PixelFormat = PixelFormat(f8(PT_LAB, 3));
    pub const LAB_16: PixelFormat = PixelFormat(f16(PT_LAB, 3));
    pub const LAB_FLT: PixelFormat = PixelFormat(ff32(PT_LAB, 3));
    pub const LAB_DBL: PixelFormat = PixelFormat(fdbl(PT_LAB, 3));
    pub const RGBA_DBL: PixelFormat = PixelFormat(fdble(PT_RGB, 3, 1));
    /// Any packed `cmsFORMAT` — escape hatch.
    pub const fn raw(code: u32) -> PixelFormat {
        PixelFormat(code)
    }
    /// `T_BYTES` — bytes per channel as encoded (0 means 8, the doubles).
    pub fn bytes(self) -> usize {
        crate::pack::t_bytes(self.0) as usize
    }
    /// `T_PREMUL` — alpha is premultiplied.
    pub fn premultiplied(&self) -> bool {
        (self.0 >> 23) & 1 != 0
    }
    /// `T_FLOAT` — floating-point samples.
    pub fn float(&self) -> bool {
        (self.0 >> 22) & 1 != 0
    }
    /// `T_OPTIMIZED` — the format was marked as optimized.
    pub fn optimized(&self) -> bool {
        (self.0 >> 21) & 1 != 0
    }
    /// `T_COLORSPACE` — the `PT_*` pixel type.
    pub fn pixel_type(&self) -> PixelType {
        PixelType((self.0 >> 16) & 31)
    }
    /// `T_SWAPFIRST` — the first channel is moved to the end.
    pub fn swapfirst(&self) -> bool {
        (self.0 >> 14) & 1 != 0
    }
    /// `T_FLAVOR` — 0 is white (subtractive).
    pub fn min_is_white(&self) -> bool {
        (self.0 >> 13) & 1 != 0
    }
    /// `T_PLANAR` — planar rather than chunky.
    pub fn planar(&self) -> bool {
        (self.0 >> 12) & 1 != 0
    }
    /// `T_ENDIAN16` — 16-bit samples are byte-swapped.
    pub fn endian16(&self) -> bool {
        (self.0 >> 11) & 1 != 0
    }
    /// `T_DOSWAP` — channels are in reverse order (BGR).
    pub fn doswap(&self) -> bool {
        (self.0 >> 10) & 1 != 0
    }
    /// `T_EXTRA` — extra (alpha) channels.
    pub fn extra(&self) -> usize {
        ((self.0 >> 7) & 7) as usize
    }
    /// `T_CHANNELS` — color channels.
    pub fn channels(&self) -> usize {
        ((self.0 >> 3) & 15) as usize
    }
    /// Bytes per channel; 8 for the doubles, whose `T_BYTES` field is 0.
    pub fn bytes_per_channel(&self) -> usize {
        match (self.0 & 7) as usize {
            0 => 8,
            n => n,
        }
    }
    /// Bytes per pixel: `bytes_per_channel * (channels + extra)`.
    pub fn bytes_per_pixel(&self) -> usize {
        self.bytes_per_channel() * (self.extra() + self.channels())
    }
}

/// `PixelType` — the `PT_*` color-space code inside a [`PixelFormat`]
/// (`lcms2-sys` `PixelType`).
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct PixelType(pub u32);

const PT_RGB: u32 = 4;
const PT_LAB: u32 = 10;
const fn f8(pt: u32, ch: u32) -> u32 {
    pt << 16 | ch << 3 | 1
}
const fn f16(pt: u32, ch: u32) -> u32 {
    pt << 16 | ch << 3 | 2
}
const fn ff32(pt: u32, ch: u32) -> u32 {
    1 << 22 | pt << 16 | ch << 3 | 4
}
// `TYPE_*_DBL`: FLOAT_SH(1) | BYTES_SH(0) — 8-byte doubles (lcms's 0 = 8).
const fn fdbl(pt: u32, ch: u32) -> u32 {
    1 << 22 | pt << 16 | ch << 3
}
const fn fdble(pt: u32, ch: u32, ex: u32) -> u32 {
    1 << 22 | pt << 16 | ex << 7 | ch << 3
}

// -- CIE type aliases --------------------------------------------------------

/// lcms2-crate type aliases — `CIEXYZ`/`CIExyY`/`CIExyYTRIPLE`/`CIELab`/`CIELCh`.
pub type CIEXYZ = types::CieXyz;
pub type CIExyY = types::CiexyY;
/// `CIExyYTRIPLE` — three chromaticities (red, green, blue primaries).
pub type CIExyYTRIPLE = types::CiexyYTriple;
/// The former spelling of [`CIExyYTRIPLE`]; it was always an xyY triple.
#[deprecated(note = "an xyY triple: use CIExyYTRIPLE, the lcms2 crate's name")]
pub type CIEXYZTRIPLE = types::CiexyYTriple;
/// `CIELab` — the lcms2 crate's name for a Lab color.
pub type CIELab = types::CieLab;
/// The shim's original spelling of [`CIELab`].
pub type CIELAB = types::CieLab;
pub type CIELCh = types::CieLCh;
/// `ProfileID` — the 16-byte profile ID in the header.
pub type ProfileID = types::ProfileId;
/// `ICCData` — the data-tag payload type.
pub type ICCData = crate::tagtypes::IccData;
/// `VideoSignalType` — the video-signal tag.
pub type VideoSignalType = crate::tagtypes::VideoSignal;
/// `MHC2Type` — the MHC2 tag.
pub type MHC2Type = crate::tagtypes::Mhc2;
/// `UcrBg` — the UCR/BG tag.
pub type UcrBg = crate::tagtypes::UcrBg;
/// `Screening` — the screening tag.
pub type Screening = crate::tagtypes::Screening;
/// `SEQ` — the profile-sequence type.
pub type SEQ = crate::named::ProfileSeqDesc;
/// `CIExyYTRIPLE` — chromaticity triple (alias above covers it).
/// `ICCMeasurementConditions`/`ICCViewingConditions`/`ColorimetricIntentImageState`
/// — the measurement/viewing wrappers.
pub type ICCMeasurementConditions = types::IccMeasurementConditions;
pub type ICCViewingConditions = crate::tagtypes::IccViewingConditions;

impl CIEXYZ {
    /// `CIEXYZ::d50()` — the D50 white point.
    pub fn d50() -> Self {
        crate::wtpnt::d50_xyz()
    }
}
impl CIExyY {
    /// `CIExyY::d50()` — D50 in xyY.
    pub fn d50() -> Self {
        crate::wtpnt::d50_xyy()
    }
}

// -- tone curves ------------------------------------------------------------

/// `FloatOrU16` — the lcms2-crate eval trait (u16 or f32 curve input).
pub trait FloatOrU16: Copy {
    /// Evaluate a tone curve at this value.
    fn eval_curve(&self, t: &ToneCurveRef) -> Self;
    /// Evaluate a pipeline on input -> output at this value type.
    fn eval_pipeline(p: &PipelineRef, input: &[Self], output: &mut [Self]);
}
impl FloatOrU16 for u16 {
    fn eval_curve(&self, t: &ToneCurveRef) -> u16 {
        t.eval16(*self)
    }
    fn eval_pipeline(p: &PipelineRef, input: &[u16], output: &mut [u16]) {
        p.eval16(input, output);
    }
}
impl FloatOrU16 for f32 {
    fn eval_curve(&self, t: &ToneCurveRef) -> f32 {
        t.eval_float(*self)
    }
    fn eval_pipeline(p: &PipelineRef, input: &[f32], output: &mut [f32]) {
        p.eval_float(input, output);
    }
}
impl FloatOrU16 for f64 {
    fn eval_curve(&self, t: &ToneCurveRef) -> f64 {
        t.eval_float(*self as f32) as f64
    }
    fn eval_pipeline(p: &PipelineRef, input: &[f64], output: &mut [f64]) {
        // the C path evaluates f64 curves via f32 — same here
        let ii: Vec<f32> = input.iter().map(|v| *v as f32).collect();
        let mut oo = vec![0f32; output.len()];
        p.eval_float(&ii, &mut oo);
        for (o, v) in output.iter_mut().zip(oo) {
            *o = v as f64;
        }
    }
}

/// `ToneCurveRef` — the lcms2-crate borrowed tone-curve view
/// (`&ToneCurve` derefs to it). This is our `gamma::ToneCurve` — the
/// alias keeps the lcms2 borrow shape without a cast.
pub type ToneCurveRef = crate::gamma::ToneCurve;

/// `ToneCurve` — the lcms2-crate owned tone curve.
/// `&ToneCurve` derefs to `&ToneCurveRef` (like `String` -> `&str`).
#[derive(Clone)]
pub struct ToneCurve(pub ToneCurveRef);
impl Deref for ToneCurve {
    type Target = ToneCurveRef;
    fn deref(&self) -> &ToneCurveRef {
        &self.0
    }
}
impl core::ops::DerefMut for ToneCurve {
    fn deref_mut(&mut self) -> &mut ToneCurveRef {
        &mut self.0
    }
}
impl ToneCurve {
    /// `ToneCurve::new(gamma)` — `cmsBuildGamma` (plain gamma exponent).
    /// Panics on NULL like the lcms2 crate's `from_ptr`.
    #[must_use]
    pub fn new(gamma: f64) -> Self {
        ToneCurve(crate::gamma::build_gamma(None, gamma).expect("cmsBuildGamma returned NULL"))
    }
    /// `ToneCurve::new_tabulated(&[u16])` — `cmsBuildTabulatedToneCurve16`.
    #[must_use]
    pub fn new_tabulated(values: &[u16]) -> Self {
        ToneCurve(
            crate::gamma::build_tabulated_tone_curve16(None, values.len() as u32, Some(values))
                .expect("cmsBuildTabulatedToneCurve16 returned NULL"),
        )
    }
    /// `ToneCurve::new_tabulated_float(&[f32])` — `cmsBuildTabulatedToneCurveFloat`.
    #[must_use]
    pub fn new_tabulated_float(values: &[f32]) -> Self {
        ToneCurve(
            crate::gamma::build_tabulated_tone_curve_float(None, values)
                .expect("cmsBuildTabulatedToneCurveFloat returned NULL"),
        )
    }
    /// `ToneCurve::new_parametric(ty, params)` — `cmsBuildParametricToneCurve`.
    pub fn new_parametric(ty: i16, params: &[f64]) -> LCMSResult<Self> {
        crate::gamma::build_parametric_tone_curve(None, ty as i32, params)
            .map(ToneCurve)
            .ok_or_else(|| last_or(types::ERROR_UNDEFINED, "build_parametric_tone_curve failed"))
    }
}

/// Methods on `ToneCurveRef` (= `gamma::ToneCurve`) carrying the
/// lcms2-crate names — inherent impls on the same-crate type.
/// `is_linear`, `is_monotonic`, `is_descending`, `is_multisegment` and
/// `estimated_gamma(precision)` have identical signatures in `lcms::api`
/// and are defined there once for both layers.
impl crate::gamma::ToneCurve {
    /// `cmsEvalToneCurve*` on a `FloatOrU16` input.
    pub fn eval<V: FloatOrU16>(&self, v: V) -> V {
        v.eval_curve(self)
    }
    /// `cmsGetToneCurveEstimatedTable`
    pub fn estimated_entries(&self) -> &[u16] {
        self.estimated_table()
    }
    /// `cmsGetToneCurveEstimatedTableEntries`
    pub fn estimated_entry_count(&self) -> u32 {
        self.estimated_table_entries()
    }
    /// `cmsSmoothToneCurve`
    pub fn smooth(&mut self, lambda: f64) -> bool {
        crate::gamma::smooth_tone_curve(None, self, lambda)
    }
    /// `cmsReverseToneCurve`
    pub fn reversed(&self) -> ToneCurve {
        ToneCurve(crate::gamma::reverse_tone_curve(self).unwrap_or_else(|| self.clone()))
    }
    /// `cmsReverseToneCurveEx`
    pub fn reversed_samples(&self, samples: usize) -> ToneCurve {
        ToneCurve(
            crate::gamma::reverse_tone_curve_ex(samples as u32, self)
                .unwrap_or_else(|| self.clone()),
        )
    }
    /// `cmsJoinToneCurve` — Y^-1(X(t)); self is X.
    pub fn join(&self, y: &ToneCurveRef, points: usize) -> ToneCurve {
        ToneCurve(
            crate::gamma::join_tone_curve(None, self, y, points as u32)
                .unwrap_or_else(|| self.clone()),
        )
    }
    /// `to_owned` on `&ToneCurveRef` -> `ToneCurve` — inherent, shadows
    /// `ToOwned` so `let z: ToneCurve = r.to_owned()` works.
    pub fn to_owned(&self) -> ToneCurve {
        ToneCurve(self.clone())
    }
}

// -- MLU / locale -------------------------------------------------------------

/// `Locale` — the lcms2-crate language/country code ("en_US").
/// `language`/`country` are `c_char[3]` matching C's
/// `cmsLanguageCode`/`cmsCountryCode` layout (2 chars + NUL).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Locale {
    pub language: [c_char; 3],
    pub country: [c_char; 3],
}
impl Locale {
    /// `Locale::none()` — the null/none locale (all zeros).
    pub fn none() -> Self {
        Locale {
            language: [0; 3],
            country: [0; 3],
        }
    }
    /// `Locale::new("en_US")` — 2-letter language, `_`, 2-letter country.
    pub fn new(s: &str) -> Self {
        let (lang, country) = s.split_at(s.len().min(3));
        let mut l = Locale::none();
        for (c, b) in l.language.iter_mut().zip(lang.bytes().take(2)) {
            *c = b as c_char;
        }
        for (c, b) in l.country.iter_mut().zip(country.bytes().take(2)) {
            *c = b as c_char;
        }
        l
    }
    /// Raw pointer accessors (`*const c_char`).
    pub fn language_ptr(&self) -> *const c_char {
        self.language.as_ptr()
    }
    pub fn country_ptr(&self) -> *const c_char {
        self.country.as_ptr()
    }
    fn from_codes(l: [u8; 3], c: [u8; 3]) -> Self {
        let mut loc = Locale::none();
        for (d, s) in loc.language.iter_mut().zip(&l[..2]) {
            *d = *s as c_char;
        }
        for (d, s) in loc.country.iter_mut().zip(&c[..2]) {
            *d = *s as c_char;
        }
        loc
    }
    /// The `[u8;3]` form our MLU fns take.
    fn l3(&self) -> [u8; 3] {
        [self.language[0] as u8, self.language[1] as u8, 0]
    }
    fn c3(&self) -> [u8; 3] {
        [self.country[0] as u8, self.country[1] as u8, 0]
    }
}
impl fmt::Display for Locale {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}{}{}{}",
            (self.language[0] as u8) as char,
            (self.language[1] as u8) as char,
            (self.country[0] as u8) as char,
            (self.country[1] as u8) as char
        )
    }
}
impl From<&str> for Locale {
    fn from(s: &str) -> Self {
        Locale::new(s)
    }
}

/// `MLURef` — the lcms2-crate borrowed MLU view (`&MLU` derefs to it).
/// Alias to `named::Mlu` — the lcms2 borrow shape without a cast.
pub type MLURef = crate::named::Mlu;
/// `MLU` — the lcms2-crate owned multi-language-unicode type.
pub struct MLU(pub MLURef);
impl Deref for MLU {
    type Target = MLURef;
    fn deref(&self) -> &MLURef {
        &self.0
    }
}
impl core::ops::DerefMut for MLU {
    fn deref_mut(&mut self) -> &mut MLURef {
        &mut self.0
    }
}
impl MLU {
    /// `MLU::new(n)` — allocate for `n` translations.
    pub fn new(n: usize) -> Self {
        MLU(crate::named::mlu_alloc(None, n.try_into().unwrap_or(u32::MAX)).unwrap_or_default())
    }
}
/// Methods on `MLURef` (= `named::Mlu`) carrying the lcms2-crate names.
/// `mlu_get_utf8` / `mlu_get_ascii`: `None` asks for the size.
type MluGetFn = fn(&crate::named::Mlu, &[u8], &[u8], Option<u32>) -> (u32, Vec<u8>);

impl crate::named::Mlu {
    /// `set_text(utf8, locale)` — UTF-8 string.
    pub fn set_text(&mut self, text: &str, locale: Locale) -> bool {
        crate::named::mlu_set_utf8(self, &locale.l3(), &locale.c3(), text.as_bytes())
    }
    /// `set_text_ascii` — ASCII only (rejects non-ASCII).
    pub fn set_text_ascii(&mut self, text: &str, locale: Locale) -> bool {
        crate::named::mlu_set_ascii(self, &locale.l3(), &locale.c3(), text.as_bytes())
    }
    /// `text(locale)` — the UTF-8 entry for the locale. Like the lcms2
    /// crate: [`Error::MissingData`] when there is none,
    /// [`Error::InvalidString`] when it does not decode.
    pub fn text(&self, locale: Locale) -> LCMSResult<String> {
        Self::fetch(self, locale, crate::named::mlu_get_utf8)
    }
    /// `text_ascii(locale)` — the 7-bit ASCII entry for the locale; errors
    /// as [`text`](Self::text).
    pub fn text_ascii(&self, locale: Locale) -> LCMSResult<String> {
        Self::fetch(self, locale, crate::named::mlu_get_ascii)
    }
    /// Size query, then a read of exactly that many bytes (no length cap).
    fn fetch(&self, locale: Locale, get: MluGetFn) -> LCMSResult<String> {
        let (lang, cntry) = (locale.l3(), locale.c3());
        let (len, _) = get(self, &lang, &cntry, None);
        if len == 0 {
            return Err(Error::MissingData);
        }
        let (n, mut buf) = get(self, &lang, &cntry, Some(len));
        buf.truncate(n as usize);
        while buf.last() == Some(&0) {
            buf.pop();
        }
        String::from_utf8(buf).map_err(|_| Error::InvalidString)
    }
    /// `translations_count`
    pub fn translations_count(&self) -> u32 {
        crate::named::mlu_translations_count(self)
    }
    /// `cmsMLUgetTranslation` — the locale the text for `locale` resolves
    /// to. The name keeps the lcms2 crate's spelling.
    pub fn tanslation(&self, locale: Locale) -> LCMSResult<Locale> {
        crate::named::mlu_get_translation(self, &locale.l3(), &locale.c3())
            .map(|(l, c)| Locale::from_codes(l, c))
            .ok_or(Error::MissingData)
    }
    /// `cmsMLUtranslationsCodes` — every stored locale. The name keeps the
    /// lcms2 crate's spelling.
    pub fn tanslations(&self) -> Vec<Locale> {
        (0..crate::named::mlu_translations_count(self))
            .filter_map(|i| crate::named::mlu_translations_codes(self, i))
            .map(|(l, c)| Locale::from_codes(l, c))
            .collect()
    }
}

// -- named colors ------------------------------------------------------------

/// `NamedColorListRef` — the lcms2-crate borrowed named-color-list view.
pub type NamedColorListRef = crate::named::NamedColorList;
/// `NamedColorList` — the lcms2-crate owned named-color list.
pub struct NamedColorList(pub NamedColorListRef);
impl Deref for NamedColorList {
    type Target = NamedColorListRef;
    fn deref(&self) -> &NamedColorListRef {
        &self.0
    }
}
impl core::ops::DerefMut for NamedColorList {
    fn deref_mut(&mut self) -> &mut NamedColorListRef {
        &mut self.0
    }
}
/// `NamedColorInfo` — a single named-color entry (lcms2-crate shape).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedColorInfo {
    pub name: String,
    pub prefix: String,
    pub suffix: String,
    pub pcs: [u16; 3],
    pub colorant: Vec<u16>,
}
impl NamedColorList {
    /// `NamedColorList::new(spot_colors, colorant_count, prefix, suffix)`.
    pub fn new(
        spot_colors: usize,
        colorant_count: usize,
        prefix: &str,
        suffix: &str,
    ) -> LCMSResult<Self> {
        crate::named::alloc_named_color_list(
            None,
            spot_colors as u32,
            colorant_count as u32,
            prefix.as_bytes(),
            suffix.as_bytes(),
        )
        .map(NamedColorList)
        .ok_or_else(|| last_or(types::ERROR_UNDEFINED, "alloc_named_color_list failed"))
    }
}
/// Methods on `NamedColorListRef` (= `named::NamedColorList`).
impl crate::named::NamedColorList {
    /// `cmsNamedColorCount`
    pub fn count(&self) -> usize {
        crate::named::named_color_count(self) as usize
    }
    /// `cmsNamedColorIndex`
    pub fn index_of(&self, name: &str) -> usize {
        self.list[..self.n_colors as usize]
            .iter()
            .position(|c| c.name[..name.len()] == *name.as_bytes())
            .map(|i| i + 1) // 1-based per C
            .unwrap_or(0)
    }
    /// `cmsNamedColorInfo` — the `index`-th entry.
    pub fn get(&self, index: usize) -> Option<NamedColorInfo> {
        let c = self.list.get(index)?;
        Some(NamedColorInfo {
            name: cstr(&c.name),
            prefix: cstr(&self.prefix),
            suffix: cstr(&self.suffix),
            pcs: c.pcs,
            colorant: c.device_colorant[..self.colorant_count as usize].to_vec(),
        })
    }
    /// All entries.
    pub fn colors(&self) -> Vec<NamedColorInfo> {
        (0..self.n_colors as usize)
            .filter_map(|i| self.get(i))
            .collect()
    }
    /// `cmsAppendNamedColor`
    pub fn append(&mut self, name: &str, pcs: [u16; 3], colorant: [u16; 16]) -> bool {
        crate::named::append_named_color(self, Some(name.as_bytes()), Some(&pcs), Some(&colorant))
    }
}
fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

// -- pipeline / stage ----------------------------------------------------------

/// `PipelineRef` — the lcms2-crate borrowed pipeline view.
pub type PipelineRef = crate::lut::Pipeline;
/// `StageRef` — the lcms2-crate borrowed stage view.
pub type StageRef = crate::lut::Stage;
/// `Pipeline` — the lcms2-crate owned pipeline.
pub struct Pipeline(pub PipelineRef);
impl Deref for Pipeline {
    type Target = PipelineRef;
    fn deref(&self) -> &PipelineRef {
        &self.0
    }
}
impl core::ops::DerefMut for Pipeline {
    fn deref_mut(&mut self) -> &mut PipelineRef {
        &mut self.0
    }
}
/// `Stage` — the lcms2-crate owned stage.
pub struct Stage(pub StageRef);
impl Deref for Stage {
    type Target = StageRef;
    fn deref(&self) -> &StageRef {
        &self.0
    }
}
impl core::ops::DerefMut for Stage {
    fn deref_mut(&mut self) -> &mut StageRef {
        &mut self.0
    }
}
impl Pipeline {
    /// `Pipeline::new(input_channels, output_channels)` — `cmsPipelineAlloc`.
    pub fn new(input_channels: usize, output_channels: usize) -> LCMSResult<Self> {
        crate::lut::pipeline_alloc(None, input_channels as u32, output_channels as u32)
            .map(Pipeline)
            .ok_or_else(|| last_or(types::ERROR_UNDEFINED, "pipeline_alloc failed"))
    }
}
/// Methods on the owned `Pipeline` wrapper — the lcms2-crate usize shape.
impl Pipeline {
    /// `cmsPipelineStageCount` — element count.
    pub fn stage_count(&self) -> usize {
        let mut n = 0;
        let mut s = self.0.elements.as_deref();
        while let Some(st) = s {
            n += 1;
            s = st.next.as_deref();
        }
        n
    }
    /// `cmsPipelineGetFirstStage` — head of the stage chain.
    pub fn first_stage(&self) -> Option<&StageRef> {
        self.0.elements.as_deref()
    }
    /// `cmsPipelineGetLastStage` — walk to the tail.
    pub fn last_stage(&self) -> Option<&StageRef> {
        let mut s = self.0.elements.as_deref()?;
        while let Some(n) = s.next.as_deref() {
            s = n;
        }
        Some(s)
    }
    /// `cmsPipelineInputChannels` (usize — the lcms2-crate return type).
    pub fn input_channels(&self) -> usize {
        self.0.input_channels as usize
    }
    /// `cmsPipelineOutputChannels` (usize).
    pub fn output_channels(&self) -> usize {
        self.0.output_channels as usize
    }
}
impl Stage {
    /// `Stage::new_identity(channels)` — `cmsStageAllocIdentity`.
    pub fn new_identity(channels: u32) -> Stage {
        Stage(crate::lut::stage_alloc_identity(None, channels))
    }
    /// `Stage::new_tone_curves(&[&ToneCurveRef])` — `cmsStageAllocToneCurves`.
    pub fn new_tone_curves(curves: &[&ToneCurveRef]) -> LCMSResult<Self> {
        crate::lut::stage_alloc_tone_curves(None, curves.len() as u32, Some(curves))
            .map(Stage)
            .ok_or_else(|| last_or(types::ERROR_UNDEFINED, "stage_alloc_tone_curves failed"))
    }
    /// `Stage::new_matrix(matrix2d, rows, cols, offsets)` — `cmsStageAllocMatrix`.
    pub fn new_matrix(
        matrix2d: &[f64],
        rows: usize,
        cols: usize,
        offsets: Option<&[f64]>,
    ) -> LCMSResult<Self> {
        crate::lut::stage_alloc_matrix(None, rows as u32, cols as u32, matrix2d, offsets)
            .map(Stage)
            .ok_or_else(|| last_or(types::ERROR_UNDEFINED, "stage_alloc_matrix failed"))
    }
}
/// Methods on the owned `Stage` wrapper.
impl Stage {
    /// `cmsStageInputChannels` / `cmsStageOutputChannels`.
    pub fn input_channels(&self) -> usize {
        self.0.input_channels as usize
    }
    pub fn output_channels(&self) -> usize {
        self.0.output_channels as usize
    }
    /// `cmsStageType` — the stage signature.
    pub fn stage_type(&self) -> u32 {
        self.0.r#type
    }
}

// -- signature enums -------------------------------------------------------------

macro_rules! sig_enum {
    ($name:ident { $( $v:ident = $u:expr ),* $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $name { $( $v, )* }
        impl $name {
            /// The raw `Signature` value.
            pub fn to_u32(self) -> u32 { match self { $( $name::$v => $u, )* } }
            /// `Signature` -> variant (`None` if unmapped).
            pub fn from_u32(u: u32) -> Option<Self> { $( if u == $u { return Some($name::$v); } )* None }
        }
        impl From<$name> for u32 { fn from(s: $name) -> u32 { s.to_u32() } }
    };
}

use crate::signatures::*;
// Variant names and values follow lcms2-sys 4.2.0 `TagSignature` (the
// enum the lcms2 crate re-exports), in its order.
sig_enum! { TagSignature {
    AToB0Tag = tag::SigAToB0Tag,
    AToB1Tag = tag::SigAToB1Tag,
    AToB2Tag = tag::SigAToB2Tag,
    BlueColorantTag = tag::SigBlueColorantTag,
    BlueTRCTag = tag::SigBlueTRCTag,
    BToA0Tag = tag::SigBToA0Tag,
    BToA1Tag = tag::SigBToA1Tag,
    BToA2Tag = tag::SigBToA2Tag,
    CalibrationDateTimeTag = tag::SigCalibrationDateTimeTag,
    CharTargetTag = tag::SigCharTargetTag,
    ChromaticAdaptationTag = tag::SigChromaticAdaptationTag,
    ChromaticityTag = tag::SigChromaticityTag,
    ColorantOrderTag = tag::SigColorantOrderTag,
    ColorantTableTag = tag::SigColorantTableTag,
    ColorantTableOutTag = tag::SigColorantTableOutTag,
    ColorimetricIntentImageStateTag = tag::SigColorimetricIntentImageStateTag,
    CopyrightTag = tag::SigCopyrightTag,
    CrdInfoTag = tag::SigCrdInfoTag,
    DataTag = tag::SigDataTag,
    DateTimeTag = tag::SigDateTimeTag,
    DeviceMfgDescTag = tag::SigDeviceMfgDescTag,
    DeviceModelDescTag = tag::SigDeviceModelDescTag,
    DeviceSettingsTag = tag::SigDeviceSettingsTag,
    DToB0Tag = tag::SigDToB0Tag,
    DToB1Tag = tag::SigDToB1Tag,
    DToB2Tag = tag::SigDToB2Tag,
    DToB3Tag = tag::SigDToB3Tag,
    BToD0Tag = tag::SigBToD0Tag,
    BToD1Tag = tag::SigBToD1Tag,
    BToD2Tag = tag::SigBToD2Tag,
    BToD3Tag = tag::SigBToD3Tag,
    GamutTag = tag::SigGamutTag,
    GrayTRCTag = tag::SigGrayTRCTag,
    GreenColorantTag = tag::SigGreenColorantTag,
    GreenTRCTag = tag::SigGreenTRCTag,
    LuminanceTag = tag::SigLuminanceTag,
    MeasurementTag = tag::SigMeasurementTag,
    MediaBlackPointTag = tag::SigMediaBlackPointTag,
    MediaWhitePointTag = tag::SigMediaWhitePointTag,
    NamedColorTag = tag::SigNamedColorTag,
    NamedColor2Tag = tag::SigNamedColor2Tag,
    OutputResponseTag = tag::SigOutputResponseTag,
    PerceptualRenderingIntentGamutTag = tag::SigPerceptualRenderingIntentGamutTag,
    Preview0Tag = tag::SigPreview0Tag,
    Preview1Tag = tag::SigPreview1Tag,
    Preview2Tag = tag::SigPreview2Tag,
    ProfileDescriptionTag = tag::SigProfileDescriptionTag,
    ProfileDescriptionMLTag = tag::SigProfileDescriptionMLTag,
    ProfileSequenceDescTag = tag::SigProfileSequenceDescTag,
    ProfileSequenceIdTag = tag::SigProfileSequenceIdTag,
    Ps2CRD0Tag = tag::SigPs2CRD0Tag,
    Ps2CRD1Tag = tag::SigPs2CRD1Tag,
    Ps2CRD2Tag = tag::SigPs2CRD2Tag,
    Ps2CRD3Tag = tag::SigPs2CRD3Tag,
    Ps2CSATag = tag::SigPs2CSATag,
    Ps2RenderingIntentTag = tag::SigPs2RenderingIntentTag,
    RedColorantTag = tag::SigRedColorantTag,
    RedTRCTag = tag::SigRedTRCTag,
    SaturationRenderingIntentGamutTag = tag::SigSaturationRenderingIntentGamutTag,
    ScreeningDescTag = tag::SigScreeningDescTag,
    ScreeningTag = tag::SigScreeningTag,
    TechnologyTag = tag::SigTechnologyTag,
    UcrBgTag = tag::SigUcrBgTag,
    ViewingCondDescTag = tag::SigViewingCondDescTag,
    ViewingConditionsTag = tag::SigViewingConditionsTag,
    VcgtTag = tag::SigVcgtTag,
    MetaTag = tag::SigMetaTag,
    ArgyllArtsTag = tag::SigArgyllArtsTag,
    CicpTag = tag::SigcicpTag,
    MHC2Tag = tag::SigMHC2Tag,
}}

sig_enum! { ColorSpaceSignature {
    Sig1colorData = colorspace::Sig1colorData,
    GrayData = colorspace::SigGrayData,
    RgbData = colorspace::SigRgbData,
    CmykData = colorspace::SigCmykData,
    LabData = colorspace::SigLabData,
    XYZData = colorspace::SigXYZData,
    LuvData = colorspace::SigLuvData,
    YCbCrData = colorspace::SigYCbCrData,
    HsvData = colorspace::SigHsvData,
    HlsData = colorspace::SigHlsData,
    CmyData = colorspace::SigCmyData,
    MCH1Data = colorspace::SigMCH1Data,
    MCH2Data = colorspace::SigMCH2Data,
    MCH3Data = colorspace::SigMCH3Data,
    MCH4Data = colorspace::SigMCH4Data,
    MCH5Data = colorspace::SigMCH5Data,
    MCH6Data = colorspace::SigMCH6Data,
    MCH7Data = colorspace::SigMCH7Data,
    MCH8Data = colorspace::SigMCH8Data,
    // The remaining `lcms2-sys` 4.2.0 variants.
    YxyData = colorspace::SigYxyData,
    MCH9Data = colorspace::SigMCH9Data,
    MCHAData = colorspace::SigMCHAData,
    MCHBData = colorspace::SigMCHBData,
    MCHCData = colorspace::SigMCHCData,
    MCHDData = colorspace::SigMCHDData,
    MCHEData = colorspace::SigMCHEData,
    MCHFData = colorspace::SigMCHFData,
    NamedData = colorspace::SigNamedData,
    Sig2colorData = colorspace::Sig2colorData,
    Sig3colorData = colorspace::Sig3colorData,
    Sig4colorData = colorspace::Sig4colorData,
    Sig5colorData = colorspace::Sig5colorData,
    Sig6colorData = colorspace::Sig6colorData,
    Sig7colorData = colorspace::Sig7colorData,
    Sig8colorData = colorspace::Sig8colorData,
    Sig9colorData = colorspace::Sig9colorData,
    Sig10colorData = colorspace::Sig10colorData,
    Sig11colorData = colorspace::Sig11colorData,
    Sig12colorData = colorspace::Sig12colorData,
    Sig13colorData = colorspace::Sig13colorData,
    Sig14colorData = colorspace::Sig14colorData,
    Sig15colorData = colorspace::Sig15colorData,
    LuvKData = colorspace::SigLuvKData,
}}

sig_enum! { ProfileClassSignature {
    InputClass = profileclass::SigInputClass,
    DisplayClass = profileclass::SigDisplayClass,
    OutputClass = profileclass::SigOutputClass,
    LinkClass = profileclass::SigLinkClass,
    AbstractClass = profileclass::SigAbstractClass,
    ColorSpaceClass = profileclass::SigColorSpaceClass,
    NamedColorClass = profileclass::SigNamedColorClass,
}}

// `ColorimetricIntentImageState` — the 'ciis' tag values (lcms2-sys names).
sig_enum! { ColorimetricIntentImageState {
    SceneColorimetryEstimates = misc::SigSceneColorimetryEstimates,
    SceneAppearanceEstimates = misc::SigSceneAppearanceEstimates,
    FocalPlaneColorimetryEstimates = misc::SigFocalPlaneColorimetryEstimates,
    ReflectionHardcopyOriginalColorimetry = misc::SigReflectionHardcopyOriginalColorimetry,
    ReflectionPrintOutputColorimetry = misc::SigReflectionPrintOutputColorimetry,
}}

sig_enum! { TechnologySignature {
    DigitalCamera = technology::SigDigitalCamera,
    FilmScanner = technology::SigFilmScanner,
    ReflectiveScanner = technology::SigReflectiveScanner,
    InkJetPrinter = technology::SigInkJetPrinter,
    ThermalWaxPrinter = technology::SigThermalWaxPrinter,
    ElectrophotographicPrinter = technology::SigElectrophotographicPrinter,
    ElectrostaticPrinter = technology::SigElectrostaticPrinter,
    DyeSublimationPrinter = technology::SigDyeSublimationPrinter,
    PhotographicPaperPrinter = technology::SigPhotographicPaperPrinter,
    FilmWriter = technology::SigFilmWriter,
    OffsetLithography = technology::SigOffsetLithography,
    Silkscreen = technology::SigSilkscreen,
    VideoMonitor = technology::SigVideoMonitor,
    VideoCamera = technology::SigVideoCamera,
    MotionPictureFilmScanner = technology::SigMotionPictureFilmScanner,
    MotionPictureFilmRecorder = technology::SigMotionPictureFilmRecorder,
}}

/// `InfoType` — the lcms2-crate info-text selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InfoType {
    Description,
    Manufacturer,
    Model,
    Copyright,
}

// -- Tag<'a> ------------------------------------------------------------------

/// `Tag<'a>` — the lcms2-crate borrowed tag object.
/// `&'a` borrows point at the `TagObject` stored in the profile — reads
/// are `&self` against a frozen profile.
#[derive(Debug)]
#[non_exhaustive]
pub enum Tag<'a> {
    /// Chromaticity (xyY triple).
    CIExyYTRIPLE(&'a CIExyYTRIPLE),
    /// A white-point / colorant XYZ.
    CIEXYZ(&'a CIEXYZ),
    /// Raw ICC data payload.
    ICCData(&'a ICCData),
    /// Measurement conditions.
    ICCMeasurementConditions(&'a ICCMeasurementConditions),
    /// Viewing conditions.
    ICCViewingConditions(&'a ICCViewingConditions),
    /// Multi-language string.
    MLU(&'a MLURef),
    /// A named-color palette.
    NamedColorList(&'a NamedColorListRef),
    /// A processing pipeline (mft/mAB/mBA/Lut tags).
    Pipeline(&'a PipelineRef),
    /// Screening.
    Screening(&'a Screening),
    /// Profile sequence descriptor.
    SEQ(&'a SEQ),
    /// An intent signature tag.
    Intent(Intent),
    /// Colorimetric-intent image state.
    ColorimetricIntentImageState(ColorimetricIntentImageState),
    /// A technology signature tag.
    Technology(TechnologySignature),
    /// A tone curve.
    ToneCurve(&'a ToneCurveRef),
    /// UCR/BG.
    UcrBg(&'a UcrBg),
    /// The vcgt three-curve tag.
    VcgtCurves([&'a ToneCurveRef; 3]),
    /// Video-signal.
    VideoSignal(&'a VideoSignalType),
    /// MHC2.
    MHC2(&'a MHC2Type),
    /// Unknown format or missing data.
    None,
}
impl Tag<'_> {
    /// `Tag::None` — the lcms2 crate's `is_none`.
    pub fn is_none(&self) -> bool {
        matches!(self, Tag::None)
    }
}

// -- profile -------------------------------------------------------------------

/// `Profile` — the lcms2-crate profile type.
/// `C` is the lcms2 context-generic (default `GlobalContext`).
/// Profiles are **frozen at construction** so `read_tag`/`has_tag`/`info`
/// are `&self` — `read_tag` borrows the stored `&TagObject` directly.
///
/// Freezing reads every tag, and C re-encodes a tag it has read when it
/// saves. A profile opened from bytes therefore also keeps the unread
/// profile, receives every edit in both, and saves (and computes its MD5 ID)
/// from the unread one: the bytes the lcms2 crate writes for the same calls.
pub struct Profile<C = GlobalContext> {
    pub(crate) icc: Box<crate::profile::IccProfile>,
    /// The profile as opened, before `freeze`; `None` for built-ins.
    pristine: Option<Box<crate::profile::IccProfile>>,
    _ctx: PhantomData<C>,
}

impl<C> Profile<C> {
    fn opened(mut icc: Box<crate::profile::IccProfile>) -> Self {
        let pristine = Some(icc.clone());
        prof::freeze(&mut icc);
        Profile {
            icc,
            pristine,
            _ctx: PhantomData,
        }
    }
    /// Apply one edit to the frozen profile and to the unread copy.
    fn edit<R>(&mut self, f: impl Fn(&mut crate::profile::IccProfile) -> R) -> R {
        if let Some(p) = self.pristine.as_mut() {
            f(p);
        }
        f(&mut self.icc)
    }
    /// The profile that saving starts from.
    fn for_save(&self) -> &crate::profile::IccProfile {
        self.pristine.as_deref().unwrap_or(&self.icc)
    }
}

impl Profile<GlobalContext> {
    /// `cmsOpenProfileFromMem`
    pub fn new_icc(data: &[u8]) -> LCMSResult<Self> {
        Self::new_icc_context(GlobalContext, data)
    }
    /// `cmsOpenProfileFromFile`
    pub fn new_file<P: AsRef<std::path::Path>>(path: P) -> std::io::Result<Self> {
        let data = std::fs::read(path)?;
        Self::new_icc(&data)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))
    }
    /// `cmsCreate_sRGBProfile`
    pub fn new_srgb() -> Self {
        Self::wrap(virt::create_srgb_profile(None))
    }
    /// `cmsCreateRGBProfile` — `transfer_function` holds the red, green
    /// and blue curves.
    pub fn new_rgb(
        white_point: &CIExyY,
        primaries: &CIExyYTRIPLE,
        transfer_function: &[&ToneCurve],
    ) -> LCMSResult<Self> {
        Self::new_rgb_context(GlobalContext, white_point, primaries, transfer_function)
    }
    /// `cmsCreateGrayProfile`
    pub fn new_gray(white_point: &CIExyY, curve: &ToneCurveRef) -> LCMSResult<Self> {
        Self::new_gray_context(GlobalContext, white_point, curve)
    }
    /// `cmsCreateLab4ProfileTHR`
    pub fn new_lab4() -> Self {
        Self::wrap(virt::create_lab4_profile(None, None))
    }
    /// `cmsCreateLab2ProfileTHR`
    pub fn new_lab2() -> Self {
        Self::wrap(virt::create_lab2_profile(None, None))
    }
    /// `cmsCreateXYZProfileTHR`
    pub fn new_xyz() -> Self {
        Self::wrap(virt::create_xyz_profile(None))
    }
    /// `cmsCreateNULLProfileTHR`
    pub fn new_null() -> Self {
        Self::wrap(virt::create_null_profile(None))
    }
    /// `cmsCreateProfilePlaceholder` — a bare profile shell.
    /// C's `cmsCreateProfilePlaceholder` defaults `color_space` to
    /// `cmsSig1colorData` ('1CLR'), `pcs` to `cmsSigXYZData`.
    pub fn new_placeholder() -> Self {
        let icc = crate::profile::IccProfile {
            color_space: crate::signatures::colorspace::Sig1colorData,
            pcs: crate::signatures::colorspace::SigXYZData,
            ..Default::default()
        };
        Profile {
            icc: Box::new(icc),
            pristine: None,
            _ctx: PhantomData,
        }
    }

    fn wrap(icc: Option<Box<crate::profile::IccProfile>>) -> Self {
        let mut icc = icc.expect("lcms profile create failed");
        prof::freeze(&mut icc);
        Profile {
            icc,
            pristine: None,
            _ctx: PhantomData,
        }
    }
}

impl<C> Profile<C> {
    /// `cmsSaveProfileToMem` — `&self` like the lcms2 crate (the save may
    /// lazy-materialize; we save a clone so the caller's profile stays
    /// untouched).
    pub fn icc(&self) -> LCMSResult<Vec<u8>> {
        let mut icc = Box::new(self.for_save().clone());
        match prof::save_profile_to_mem(&mut icc) {
            Some(b) => Ok(b),
            None => Err(last_or(types::ERROR_WRITE, "save_profile_to_mem failed")),
        }
    }
    /// `cmsGetDeviceClass`
    /// An unknown class reads as `InputClass`, as in the lcms2 crate.
    pub fn device_class(&self) -> ProfileClassSignature {
        ProfileClassSignature::from_u32(self.icc.device_class)
            .unwrap_or(ProfileClassSignature::InputClass)
    }
    /// `cmsGetColorSpace`; an unknown space reads as `Sig1colorData`, as in
    /// the lcms2 crate.
    pub fn color_space(&self) -> ColorSpaceSignature {
        ColorSpaceSignature::from_u32(self.icc.color_space)
            .unwrap_or(ColorSpaceSignature::Sig1colorData)
    }
    /// `cmsGetPCS`; an unknown space reads as `XYZData`, as in the lcms2 crate.
    pub fn pcs(&self) -> ColorSpaceSignature {
        ColorSpaceSignature::from_u32(self.icc.pcs).unwrap_or(ColorSpaceSignature::XYZData)
    }
    /// `cmsSetPCS`
    pub fn set_pcs(&mut self, pcs: ColorSpaceSignature) {
        self.edit(|p| p.pcs = pcs.to_u32());
    }
    /// `cmsGetProfileVersion` — the header version as `n.m`.
    pub fn version(&self) -> f64 {
        prof::get_profile_version(&self.icc)
    }
    /// `cmsSetProfileVersion`
    pub fn set_version(&mut self, ver: f64) {
        self.edit(|p| prof::set_profile_version(p, ver));
    }
    /// `cmsSetEncodedICCversion`. Takes `&mut self`; the lcms2 crate takes
    /// `&self` because C mutates through the handle.
    pub fn set_encoded_icc_version(&mut self, v: u32) {
        self.edit(|p| prof::set_encoded_icc_version(p, v));
    }
    /// `cmsGetHeaderManufacturer`
    pub fn header_manufacturer(&self) -> u32 {
        self.icc.manufacturer
    }
    /// `cmsSetHeaderManufacturer`
    pub fn set_header_manufacturer(&mut self, m: u32) {
        self.edit(|p| p.manufacturer = m);
    }
    /// `cmsGetHeaderModel`
    pub fn header_model(&self) -> u32 {
        self.icc.model
    }
    /// `cmsSetHeaderModel`
    pub fn set_header_model(&mut self, m: u32) {
        self.edit(|p| p.model = m);
    }
    /// `cmsSetHeaderAttributes`
    pub fn set_header_attributes(&mut self, flags: u64) {
        self.edit(|p| p.attributes = flags);
    }
    /// `cmsSetHeaderFlags`
    pub fn set_header_flags(&mut self, flags: u32) {
        self.edit(|p| p.flags = flags);
    }
    /// `cmsSetHeaderRenderingIntent`
    pub fn set_header_rendering_intent(&mut self, intent: Intent) {
        self.edit(|p| p.rendering_intent = intent as u32);
    }
    /// `cmsGetHeaderProfileID`
    pub fn profile_id(&self) -> ProfileID {
        self.icc.profile_id
    }
    /// `cmsSetHeaderProfileID`
    pub fn set_profile_id(&mut self, id: ProfileID) {
        self.edit(|p| p.profile_id = id);
    }
    /// `cmsMD5computeID` — store the profile's MD5 ID in the header.
    pub fn set_default_profile_id(&mut self) {
        // C hashes the saved bytes; the unread copy saves as the lcms2 crate
        // would.
        let base = self.pristine.as_deref_mut().unwrap_or(&mut self.icc);
        crate::md5::compute_id(base);
        let id = base.profile_id;
        self.icc.profile_id = id;
    }
    /// The signature of every tag, in tag-table order; an unknown signature
    /// reads as `AToB0Tag`, as in the lcms2 crate.
    pub fn tag_signatures(&self) -> Vec<TagSignature> {
        self.icc.tag_names[..self.icc.tag_count as usize]
            .iter()
            .map(|&t| TagSignature::from_u32(t).unwrap_or(TagSignature::AToB0Tag))
            .collect()
    }
    /// `cmsLinkTag` — make `sig` share `dst`'s data.
    pub fn link_tag(&mut self, sig: TagSignature, dst: TagSignature) -> bool {
        self.edit(|p| crate::profile::cms_link_tag(p, sig.to_u32(), dst.to_u32()))
    }
    /// `cmsIsMatrixShaper`
    pub fn is_matrix_shaper(&self) -> bool {
        crate::sm::is_matrix_shaper(&self.icc)
    }
    /// `cmsIsCLUT` — `used_direction` is `LCMS_USED_AS_INPUT` (0),
    /// `_OUTPUT` (1) or `_PROOF` (2).
    pub fn is_clut(&self, intent: Intent, used_direction: u32) -> bool {
        crate::io1::is_clut(&self.icc, intent as u32, used_direction as i32)
    }
    /// `cmsIsIntentSupported`
    pub fn is_intent_supported(&self, intent: Intent, used_direction: u32) -> bool {
        crate::io1::is_intent_supported(&self.icc, intent as u32, used_direction as i32)
    }
    /// `cmsDetectBlackPoint(.., intent, 0)`
    pub fn detect_black_point(&self, intent: Intent) -> Option<CIEXYZ> {
        crate::sm::detect_black_point(&mut self.icc.clone(), intent as u32, 0)
    }
    /// `cmsDetectDestinationBlackPoint(.., intent, 0)`
    pub fn detect_destination_black_point(&self, intent: Intent) -> Option<CIEXYZ> {
        crate::sm::detect_destination_black_point(&mut self.icc.clone(), intent as u32, 0)
    }
    /// `cmsDetectTAC` — total area coverage, in percent.
    pub fn detect_tac(&self) -> f64 {
        crate::cnvrt::dbg_detect_tac(&mut self.icc.clone())
    }
    /// Save the profile to a file (`icc()` then a write).
    pub fn save_profile_to_file(&mut self, path: &std::path::Path) -> std::io::Result<()> {
        let data = self.icc().map_err(std::io::Error::other)?;
        std::fs::write(path, data)
    }
    /// `cmsGetEncodedICCversion`
    pub fn encoded_icc_version(&self) -> u32 {
        self.icc.version
    }
    /// `cmsGetHeaderAttributes`
    pub fn header_attributes(&self) -> u64 {
        self.icc.attributes
    }
    /// `cmsGetHeaderFlags`
    pub fn header_flags(&self) -> u32 {
        self.icc.flags
    }
    /// `cmsGetHeaderCreator`
    pub fn header_creator(&self) -> u32 {
        self.icc.creator
    }
    /// `cmsGetHeaderProfileID`
    pub fn header_profile_id(&self) -> crate::types::ProfileId {
        self.icc.profile_id
    }
    /// `cmsGetHeaderRenderingIntent`
    pub fn header_rendering_intent(&self) -> Intent {
        Intent::from(self.icc.rendering_intent)
    }
    /// `cmsGetTagCount`
    pub fn tag_count(&self) -> u32 {
        self.icc.tag_count
    }
    /// `cmsGetTagSignature`
    pub fn tag_signature(&self, i: u32) -> TagSignature {
        TagSignature::from_u32(self.icc.tag_names.get(i as usize).copied().unwrap_or(0))
            .unwrap_or(TagSignature::ProfileDescriptionTag)
    }
    /// `cmsIsTag` — tag present.
    pub fn is_tag(&self, sig: TagSignature) -> bool {
        crate::profile::cms_is_tag(&self.icc, sig.to_u32())
    }

    // -- tag access (frozen profile — `&self` reads, `&mut` writes) -----------

    /// `read_tag` — the lcms2-crate `Profile::read_tag`, `&self`.
    /// Returns `Tag<'a>` borrowing the stored `&TagObject`;
    /// `Tag::None` for absent/unmapped tags (matches the lcms2 crate,
    /// which returns `Tag` not `Option<Tag>`).
    pub fn read_tag<'a>(&'a self, sig: TagSignature) -> Tag<'a> {
        let Some(obj) = prof::read_tag_frozen(&self.icc, sig.to_u32()) else {
            return Tag::None;
        };
        match obj {
            TagObject::Xyz(x) => Tag::CIEXYZ(x),
            TagObject::Mlu(m) => Tag::MLU(m),
            TagObject::Curve(c) | TagObject::ParametricCurve(c) => Tag::ToneCurve(c),
            TagObject::NamedColor(l) | TagObject::ColorantTable(l) => Tag::NamedColorList(l),
            TagObject::Vcgt(VcgtData::Curves(c)) => Tag::VcgtCurves([&c[0], &c[1], &c[2]]),
            TagObject::Chromaticity(c) => Tag::CIExyYTRIPLE(c),
            TagObject::Data(d) => Tag::ICCData(d),
            TagObject::Lut8(l)
            | TagObject::Lut16(l)
            | TagObject::LutA2B(l)
            | TagObject::LutB2A(l) => Tag::Pipeline(l),
            TagObject::Mpe(l) => Tag::Pipeline(l),
            TagObject::Measurement(m) => Tag::ICCMeasurementConditions(m),
            TagObject::ViewingConditions(v) => Tag::ICCViewingConditions(v),
            TagObject::UcrBg(u) => Tag::UcrBg(u),
            TagObject::Screening(s) => Tag::Screening(s),
            TagObject::ProfileSeqDesc(s) | TagObject::ProfileSeqId(s) => Tag::SEQ(s),
            TagObject::Mhc2(m) => Tag::MHC2(m),
            // signatureType tags, decoded per tag as the lcms2 crate does
            TagObject::Signature(s) => match sig {
                TagSignature::ColorimetricIntentImageStateTag => {
                    ColorimetricIntentImageState::from_u32(*s)
                        .map_or(Tag::None, Tag::ColorimetricIntentImageState)
                }
                TagSignature::PerceptualRenderingIntentGamutTag
                | TagSignature::SaturationRenderingIntentGamutTag => {
                    Intent::from_u32(*s).map_or(Tag::None, Tag::Intent)
                }
                TagSignature::TechnologyTag => {
                    TechnologySignature::from_u32(*s).map_or(Tag::None, Tag::Technology)
                }
                _ => Tag::None,
            },
            TagObject::VideoSignal(v) => Tag::VideoSignal(v),
            _ => Tag::None,
        }
    }
    /// `write_tag` — `&mut self` (mutates the stored object).
    pub fn write_tag(&mut self, sig: TagSignature, tag: Tag) -> bool {
        let obj = match tag {
            Tag::CIEXYZ(x) => TagObject::Xyz(*x),
            Tag::MLU(m) => TagObject::Mlu(m.clone()),
            Tag::ToneCurve(c) => TagObject::Curve(c.clone()),
            Tag::VcgtCurves(v) => TagObject::Vcgt(VcgtData::Curves(Box::new([
                v[0].clone(),
                v[1].clone(),
                v[2].clone(),
            ]))),
            Tag::CIExyYTRIPLE(c) => TagObject::Chromaticity(*c),
            Tag::ICCData(d) => TagObject::Data(d.clone()),
            // One cmsNAMEDCOLORLIST serves ncl2 and the colorant tables;
            // the port keeps them apart by tag object.
            Tag::NamedColorList(l)
                if matches!(
                    sig.to_u32(),
                    tag::SigColorantTableTag | tag::SigColorantTableOutTag
                ) =>
            {
                TagObject::ColorantTable(l.clone())
            }
            Tag::NamedColorList(l) => TagObject::NamedColor(l.clone()),
            Tag::Pipeline(p) => TagObject::Lut16(p.clone()),
            Tag::ICCMeasurementConditions(m) => TagObject::Measurement(*m),
            Tag::ICCViewingConditions(v) => TagObject::ViewingConditions(v.clone()),
            Tag::UcrBg(u) => TagObject::UcrBg(u.clone()),
            Tag::Screening(s) => TagObject::Screening(s.clone()),
            Tag::SEQ(s) => TagObject::ProfileSeqDesc(s.clone()),
            Tag::MHC2(m) => TagObject::Mhc2(m.clone()),
            Tag::ColorimetricIntentImageState(state) => TagObject::Signature(state.to_u32()),
            Tag::Intent(intent) => TagObject::Signature(intent as u32),
            Tag::Technology(tech) => TagObject::Signature(tech.to_u32()),
            Tag::VideoSignal(v) => TagObject::VideoSignal(*v),
            Tag::None => return false,
        };
        self.edit(|p| crate::profile::cms_write_tag(p, sig.to_u32(), Some(obj.clone())))
    }
    /// `has_tag` — `&self`, tag present.
    pub fn has_tag(&self, sig: TagSignature) -> bool {
        self.is_tag(sig)
    }
    /// `remove_tag` — `cmsWriteTag(.., NULL)`; `false` if nothing was removed.
    pub fn remove_tag(&mut self, sig: TagSignature) -> bool {
        self.edit(|p| crate::profile::cms_write_tag(p, sig.to_u32(), None))
    }
    /// `set_color_space` — `&mut self`.
    pub fn set_color_space(&mut self, s: ColorSpaceSignature) {
        self.edit(|p| p.color_space = s.to_u32());
    }
    /// `set_device_class` — `&mut self`.
    pub fn set_device_class(&mut self, c: ProfileClassSignature) {
        self.edit(|p| p.device_class = c.to_u32());
    }
    /// `info(InfoType, Locale)` — `&self`; description/manufacturer/
    /// copyright text from the MLU tags.
    pub fn info(&self, ty: InfoType, locale: Locale) -> Option<String> {
        let sig = match ty {
            InfoType::Description => tag::SigProfileDescriptionTag,
            InfoType::Manufacturer => tag::SigDeviceMfgDescTag,
            InfoType::Model => tag::SigDeviceModelDescTag,
            InfoType::Copyright => tag::SigCopyrightTag,
        };
        let obj = prof::read_tag_frozen(&self.icc, sig)?;
        if let TagObject::Mlu(m) = obj {
            let (n, mut buf) = crate::named::mlu_get_utf8(m, &locale.l3(), &locale.c3(), Some(256));
            if n == 0 {
                None
            } else {
                buf.truncate(n as usize);
                while buf.last() == Some(&0) {
                    buf.pop();
                }
                String::from_utf8(buf).ok()
            }
        } else {
            None
        }
    }
    /// The raw parity-layer profile.
    pub fn inner(&self) -> &crate::profile::IccProfile {
        &self.icc
    }
    /// `&mut` — for plan-building (lazy materialization).
    pub fn inner_mut(&mut self) -> &mut crate::profile::IccProfile {
        // Edits made here reach only the frozen profile; later saves
        // re-encode every tag from it.
        self.pristine = None;
        &mut self.icc
    }
}

impl<C> fmt::Debug for Profile<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let l = Locale::none();
        f.debug_struct("Profile")
            .field("Description", &self.info(InfoType::Description, l))
            .field("Manufacturer", &self.info(InfoType::Manufacturer, l))
            .field("Model", &self.info(InfoType::Model, l))
            .field("Copyright", &self.info(InfoType::Copyright, l))
            .finish()
    }
}
// Profile is Send + Sync via field auto-impls (Box<IccProfile> + PhantomData
// — `forbid(unsafe_code)` can't `unsafe impl`; the fields carry it.)

// -- transform -----------------------------------------------------------------

/// `Transform<I, O>` — the lcms2-crate typed transform.
/// `I`/`O` are `Pod` pixel types (`[u8;3]`, `(u8,u8,u8)`, `RGB<u8>`, ...).
/// The per-run pixel cache is a `Mutex<TransformScratch>` so
/// `transform_pixels` is `&self` — matching the lcms2 API shape and
/// keeping the warm `_cmsCACHE` semantics.
pub struct Transform<I, O, C = GlobalContext, F = AllowCache> {
    /// The C-shape transform (plan + scratch together) behind a Mutex —
    /// `transform_pixels`/`new_device_link` take `&self` but the pixel
    /// cache needs `&mut`, matching C's per-transform `_cmsCACHE`.
    inner: Mutex<xform::Transform>,
    _i: PhantomData<I>,
    _o: PhantomData<O>,
    _c: PhantomData<C>,
    _f: PhantomData<F>,
}

impl<I: Copy + bytemuck::Pod, O: Copy + bytemuck::Pod> Transform<I, O, GlobalContext, AllowCache> {
    /// `cmsCreateTransform` — no flags.
    pub fn new(
        input: &Profile,
        in_format: PixelFormat,
        output: &Profile,
        out_format: PixelFormat,
        intent: Intent,
    ) -> LCMSResult<Self> {
        Self::new_context(GlobalContext, input, in_format, output, out_format, intent)
    }

    /// `cmsCreateTransform` with flags.
    pub fn with_flags(
        input: &Profile,
        in_format: PixelFormat,
        output: &Profile,
        out_format: PixelFormat,
        intent: Intent,
        flags: Flags,
    ) -> LCMSResult<Self> {
        Self::new_flags_context(
            GlobalContext,
            input,
            in_format,
            output,
            out_format,
            intent,
            flags,
        )
    }

    /// `cmsCreateTransform` with flags of either cache marker; the
    /// transform keeps the default `AllowCache` type, as in the lcms2 crate.
    pub fn new_flags<Fl: CacheFlag>(
        input: &Profile,
        in_format: PixelFormat,
        output: &Profile,
        out_format: PixelFormat,
        intent: Intent,
        flags: Flags<Fl>,
    ) -> LCMSResult<Self> {
        Self::new_flags_context(
            GlobalContext,
            input,
            in_format,
            output,
            out_format,
            intent,
            flags.allow_cache(),
        )
    }

    /// `cmsCreateMultiprofileTransform` — a chain of profiles.
    pub fn new_multiprofile(
        profiles: &[&Profile],
        in_format: PixelFormat,
        out_format: PixelFormat,
        intent: Intent,
        flags: Flags,
    ) -> LCMSResult<Self> {
        Self::new_multiprofile_context(
            GlobalContext,
            profiles,
            in_format,
            out_format,
            intent,
            flags,
        )
    }

    /// `cmsCreateProofingTransform` — `input -> output` while simulating
    /// `proofing`. With `SOFT_PROOFING` the output shows what `proofing`
    /// would reproduce (via `proofing_intent`); with `GAMUT_CHECK` colors it
    /// can't reproduce become the alarm codes. Without either flag this is a
    /// plain transform, as in C.
    #[allow(clippy::too_many_arguments)]
    pub fn new_proofing(
        input: &Profile,
        in_format: PixelFormat,
        output: &Profile,
        out_format: PixelFormat,
        proofing: &Profile,
        intent: Intent,
        proofing_intent: Intent,
        flags: Flags,
    ) -> LCMSResult<Self> {
        Self::new_proofing_context(
            GlobalContext,
            input,
            in_format,
            output,
            out_format,
            proofing,
            intent,
            proofing_intent,
            flags,
        )
    }

    /// The same as [`Transform::new_proofing`]; kept for existing callers.
    #[allow(clippy::too_many_arguments)]
    #[deprecated(note = "identical to new_proofing")]
    pub fn new_proofing_flags(
        input: &Profile,
        in_format: PixelFormat,
        output: &Profile,
        out_format: PixelFormat,
        proofing: &Profile,
        intent: Intent,
        proofing_intent: Intent,
        flags: Flags,
    ) -> LCMSResult<Self> {
        Self::new_proofing(
            input,
            in_format,
            output,
            out_format,
            proofing,
            intent,
            proofing_intent,
            flags,
        )
    }
}

impl<I: Copy + bytemuck::Pod, O: Copy + bytemuck::Pod, C: sealed::Context>
    Transform<I, O, C, AllowCache>
{
    /// `cmsCreateTransformTHR` — no flags.
    pub fn new_context(
        context: impl AsRef<C>,
        input: &Profile<C>,
        in_format: PixelFormat,
        output: &Profile<C>,
        out_format: PixelFormat,
        intent: Intent,
    ) -> LCMSResult<Self> {
        Self::new_flags_context(
            context,
            input,
            in_format,
            output,
            out_format,
            intent,
            Flags::NONE,
        )
    }
}

impl<I: Copy + bytemuck::Pod, O: Copy + bytemuck::Pod, C: sealed::Context, F: CacheFlag>
    Transform<I, O, C, F>
{
    /// `cmsCreateExtendedTransform` with C's per-profile settings:
    /// black-point compensation from the flags (unless `bpc` overrides it)
    /// and the context's adaptation state for every profile.
    #[allow(clippy::too_many_arguments)]
    fn link(
        context: &C,
        profiles: &[&crate::profile::IccProfile],
        intents: &[u32],
        bpc: Option<&[bool]>,
        gamut: Option<&crate::profile::IccProfile>,
        in_format: PixelFormat,
        out_format: PixelFormat,
        flags: u32,
    ) -> LCMSResult<Self> {
        let ctx = context.port_context();
        let mut profs: Vec<Box<crate::profile::IccProfile>> =
            profiles.iter().map(|&p| Box::new(p.clone())).collect();
        let do_bpc = flags & types::FLAGS_BLACKPOINTCOMPENSATION != 0;
        let mut bpc = match bpc {
            Some(b) => b.to_vec(),
            None => vec![do_bpc; profs.len()],
        };
        let adaptation = vec![xform::get_adaptation_state(ctx.as_ref()); profs.len()];
        let mut gamut = gamut.cloned();
        let gamut_pcs_position = if gamut.is_some() { 1 } else { 0 };
        let t = xform::create_extended_transform(
            ctx,
            &mut profs,
            &mut bpc,
            intents,
            &adaptation,
            gamut.as_mut(),
            gamut_pcs_position,
            in_format.0,
            out_format.0,
            flags,
        )
        .ok_or_else(|| last_or(types::ERROR_UNDEFINED, "transform creation failed"))?;
        Ok(Transform {
            inner: Mutex::new(*t),
            _i: PhantomData,
            _o: PhantomData,
            _c: PhantomData,
            _f: PhantomData,
        })
    }

    /// `cmsCreateTransformTHR`
    pub fn new_flags_context(
        context: impl AsRef<C>,
        input: &Profile<C>,
        in_format: PixelFormat,
        output: &Profile<C>,
        out_format: PixelFormat,
        intent: Intent,
        flags: Flags<F>,
    ) -> LCMSResult<Self> {
        Self::new_multiprofile_context(
            context,
            &[input, output],
            in_format,
            out_format,
            intent,
            flags,
        )
    }

    /// `cmsCreateMultiprofileTransformTHR`
    pub fn new_multiprofile_context(
        context: impl AsRef<C>,
        profiles: &[&Profile<C>],
        in_format: PixelFormat,
        out_format: PixelFormat,
        intent: Intent,
        flags: Flags<F>,
    ) -> LCMSResult<Self> {
        let icc: Vec<&crate::profile::IccProfile> = profiles.iter().map(|p| &*p.icc).collect();
        let intents = vec![intent as u32; icc.len()];
        Self::link(
            context.as_ref(),
            &icc,
            &intents,
            None,
            None,
            in_format,
            out_format,
            flags.0,
        )
    }

    /// `cmsCreateProofingTransformTHR` — see [`Transform::new_proofing`].
    #[allow(clippy::too_many_arguments)]
    pub fn new_proofing_context(
        context: impl AsRef<C>,
        input: &Profile<C>,
        in_format: PixelFormat,
        output: &Profile<C>,
        out_format: PixelFormat,
        proofing: &Profile<C>,
        intent: Intent,
        proofing_intent: Intent,
        flags: Flags<F>,
    ) -> LCMSResult<Self> {
        if flags.0 & (types::FLAGS_SOFTPROOFING | types::FLAGS_GAMUTCHECK) == 0 {
            return Self::new_flags_context(
                context, input, in_format, output, out_format, intent, flags,
            );
        }
        // C: {Input, Proofing, Proofing, Output}, intents {nIntent, nIntent,
        // RELATIVE_COLORIMETRIC, ProofingIntent}, BPC {DoBPC, DoBPC, 0, 0},
        // gamut-check profile = Proofing at chain position 1.
        let do_bpc = flags.0 & types::FLAGS_BLACKPOINTCOMPENSATION != 0;
        let intent = intent as u32;
        Self::link(
            context.as_ref(),
            &[&input.icc, &proofing.icc, &proofing.icc, &output.icc],
            &[
                intent,
                intent,
                Intent::RelativeColorimetric as u32,
                proofing_intent as u32,
            ],
            Some(&[do_bpc, do_bpc, false, false]),
            Some(&proofing.icc),
            in_format,
            out_format,
            flags.0,
        )
    }
}

impl<I, O, C, F> Transform<I, O, C, F> {
    /// `cmsGetTransformInputFormat`
    pub fn input_format(&self) -> PixelFormat {
        PixelFormat(
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .input_format,
        )
    }
    /// `cmsGetTransformOutputFormat`
    pub fn output_format(&self) -> PixelFormat {
        PixelFormat(
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .output_format,
        )
    }
    /// The same as [`Transform::input_format`] (both names exist in the lcms2 crate).
    pub fn input_pixel_format(&self) -> PixelFormat {
        self.input_format()
    }
    /// The same as [`Transform::output_format`].
    pub fn output_pixel_format(&self) -> PixelFormat {
        self.output_format()
    }
}

impl<I, O, C, F> fmt::Debug for Transform<I, O, C, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transform")
            .field("input_format", &self.input_format())
            .field("output_format", &self.output_format())
            .finish_non_exhaustive()
    }
}

impl<I, O, F> Transform<I, O, GlobalContext, F> {
    /// `cmsSetAdaptationState(-1)` — the global adaptation state.
    pub fn global_adaptation_state() -> f64 {
        xform::get_adaptation_state(None)
    }
    /// `cmsSetAdaptationState` — for absolute-colorimetric transforms made
    /// after this call.
    pub fn set_global_adaptation_state(value: f64) {
        xform::set_adaptation_state(None, value);
    }
    /// `cmsGetAlarmCodes` — the global out-of-gamut codes.
    pub fn global_alarm_codes() -> [u16; 16] {
        xform::get_alarm_codes(None)
    }
    /// `cmsSetAlarmCodes`
    pub fn set_global_alarm_codes(codes: [u16; 16]) {
        xform::set_alarm_codes(None, &codes);
    }
}

impl<I: Copy + bytemuck::Pod, O: Copy + bytemuck::Pod, C, F> Transform<I, O, C, F> {
    /// `cmsDoTransform` on typed pixel slices — `&self` like the lcms2
    /// crate; the scratch is the locked per-transform cache.
    pub fn transform_pixels(&self, src: &[I], dst: &mut [O]) {
        let n = src.len().min(dst.len()) as u32;
        let ib: &[u8] = bytemuck::cast_slice(src);
        let ob: &mut [u8] = bytemuck::cast_slice_mut(dst);
        let mut xf = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        xf.do_transform(ib, ob, n);
    }

    /// `transform_in_place` — same buffer in/out (I == O layout).
    /// Implemented via a temporary copy — transforms are
    /// pixel-independent, so copy-in-place preserves semantics
    /// exactly. (`transform_pixels_uninit` is omitted: a
    /// `forbid(unsafe_code)` crate can't return `&mut [O]` over
    /// `MaybeUninit`.)
    pub fn transform_in_place(&self, buf: &mut [I]) {
        let tmp: Vec<I> = buf.to_vec();
        let n = buf.len() as u32;
        let mut xf = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        xf.do_transform(bytemuck::cast_slice(&tmp), bytemuck::cast_slice_mut(buf), n);
    }
}

// -- crate fns -------------------------------------------------------------

/// `lcms2::version()` — `cmsGetEncodedCMMversion`.
pub fn version() -> u32 {
    types::LCMS_VERSION
}
/// `lcms2::white_point_from_temp(temp_k)` — `cmsWhitePointFromTemp`.
pub fn white_point_from_temp(temp_k: f64) -> Option<CIExyY> {
    crate::wtpnt::white_point_from_temp(temp_k)
}
/// `lcms2::xyY2XYZ` — `cmsxyY2XYZ`.
#[allow(
    non_snake_case,
    reason = "the lcms2 crate's name, for drop-in compatibility"
)]
pub fn xyY2XYZ(xyy: &CIExyY) -> CIEXYZ {
    crate::pcs::xyy2xyz(xyy)
}
/// `lcms2::XYZ2xyY` — `cmsXYZ2xyY`.
#[allow(
    non_snake_case,
    reason = "the lcms2 crate's name, for drop-in compatibility"
)]
pub fn XYZ2xyY(xyz: &CIEXYZ) -> CIExyY {
    crate::pcs::xyz2xyy(xyz)
}

// -- extension traits (lcms2's `ext.rs`) --------------------------------------

/// `ColorSpaceSignatureExt` — `channels()` + `pixel_type()` on the sig.
pub trait ColorSpaceSignatureExt: Sized + Copy {
    /// `cmsChannelsOf` — channel count (3 on error, matching lcms2's quirk).
    fn channels(self) -> u32;
    /// `PixelType` — the packed-format pixel-type bits for the color space.
    fn pixel_type(self) -> PixelType;
}
impl ColorSpaceSignatureExt for ColorSpaceSignature {
    fn channels(self) -> u32 {
        crate::pcs::channels_of(self.to_u32())
    }
    /// `_cmsLCMScolorSpace` — the `PT_*` code; 0 (`PT_ANY`) if unknown.
    fn pixel_type(self) -> PixelType {
        PixelType(crate::pcs::lcms_color_space(self.to_u32()) as u32)
    }
}

/// `CIEXYZExt` — adaptation + Lab conversion + ICC-encoded decode.
pub trait CIEXYZExt: Sized {
    /// `cmsAdaptToIlluminant` — Bradford-adapt to a target illuminant.
    fn adapt_to_illuminant(
        &self,
        source_white_point: &CIEXYZ,
        illuminant: &CIEXYZ,
    ) -> Option<CIEXYZ>;
    /// `cmsXYZ2Lab`.
    fn to_lab(&self, white_point: &CIEXYZ) -> CIELAB;
    /// `cmsXYZ2Encoded` — decode an ICC-encoded XYZ.
    fn from_encoded(icc: &[u16; 3]) -> Self;
}
impl CIEXYZExt for CIEXYZ {
    fn adapt_to_illuminant(&self, swp: &CIEXYZ, ill: &CIEXYZ) -> Option<CIEXYZ> {
        crate::wtpnt::adapt_to_illuminant(swp, ill, self)
    }
    fn to_lab(&self, white_point: &CIEXYZ) -> CIELAB {
        crate::pcs::xyz2lab(Some(white_point), self)
    }
    fn from_encoded(icc: &[u16; 3]) -> Self {
        crate::pcs::xyz_encoded2float(*icc)
    }
}

/// `CIExzYExt` — the lcms2-crate white-point extension (their `CIExzYExt`
/// naming kept for drop-in compat).
pub trait CIExzYExt: Sized {
    /// `cmsTempFromWhitePoint` — correlated color temperature from chromaticity.
    fn temp(&self) -> Option<f64>;
}
impl CIExzYExt for CIExyY {
    fn temp(&self) -> Option<f64> {
        crate::wtpnt::temp_from_white_point(self)
    }
}

/// `CIELabExt` — the delta-E family + encoded/convert + desaturate.
pub trait CIELabExt: Sized {
    /// `cmsCIE2000DeltaE`
    fn cie2000_delta_e(&self, other: &CIELAB, kl: f64, kc: f64, kh: f64) -> f64;
    /// `cmsCIE94DeltaE`
    fn cie94_delta_e(&self, other: &CIELAB) -> f64;
    /// `cmsCMCdeltaE`
    fn cmc_delta_e(&self, other: &CIELAB, l: f64, c: f64) -> f64;
    /// `cmsBFDdeltaE`
    fn bfd_delta_e(&self, other: &CIELAB) -> f64;
    /// `cmsDeltaE`
    fn delta_e(&self, other: &CIELAB) -> f64;
    /// `cmsDesaturateLab`
    fn desaturate(&mut self, amax: f64, amin: f64, bmax: f64, bmin: f64) -> bool;
    /// `cmsFloat2LabEncoded` — ICC-encoded Lab.
    fn encoded(&self) -> [u16; 3];
    /// `cmsFloat2LabEncodedV2`
    fn encoded_v2(&self) -> [u16; 3];
    /// `cmsLabEncoded2Float` — decode the ICC-encoded form.
    fn from_encoded(icc: &[u16; 3]) -> Self;
    /// `cmsLabEncoded2FloatV2`
    fn from_encoded_v2(icc: &[u16; 3]) -> Self;
    /// `cmsLab2XYZ` — white point is D50-relative.
    fn to_xyz(&self, white_point: &CIEXYZ) -> CIEXYZ;
}
impl CIELabExt for CIELAB {
    fn cie2000_delta_e(&self, o: &CIELAB, kl: f64, kc: f64, kh: f64) -> f64 {
        crate::pcs::cie2000_delta_e(self, o, kl, kc, kh)
    }
    fn cie94_delta_e(&self, o: &CIELAB) -> f64 {
        crate::pcs::cie94_delta_e(self, o)
    }
    fn cmc_delta_e(&self, o: &CIELAB, l: f64, c: f64) -> f64 {
        crate::pcs::cmc_delta_e(self, o, l, c)
    }
    fn bfd_delta_e(&self, o: &CIELAB) -> f64 {
        crate::pcs::bfd_delta_e(self, o)
    }
    fn delta_e(&self, o: &CIELAB) -> f64 {
        crate::pcs::delta_e(self, o)
    }
    fn desaturate(&mut self, amax: f64, amin: f64, bmax: f64, bmin: f64) -> bool {
        crate::sm::desaturate_lab(self, amax, amin, bmax, bmin)
    }
    fn encoded(&self) -> [u16; 3] {
        crate::pcs::float2lab_encoded(self)
    }
    fn encoded_v2(&self) -> [u16; 3] {
        crate::pcs::float2lab_encoded_v2(self)
    }
    fn from_encoded(icc: &[u16; 3]) -> Self {
        crate::pcs::lab_encoded2float(*icc)
    }
    fn from_encoded_v2(icc: &[u16; 3]) -> Self {
        crate::pcs::lab_encoded2float_v2(*icc)
    }
    fn to_xyz(&self, white_point: &CIEXYZ) -> CIEXYZ {
        crate::pcs::lab2xyz(Some(white_point), self)
    }
}

// -- CIECAM02 -----------------------------------------------------------------

/// `ViewingConditions` — CIECAM02 viewing conditions, with the field names
/// of `lcms2-sys` `ViewingConditions` (C's `cmsViewingConditions`).
#[derive(Debug, Copy, Clone, Default, PartialEq)]
#[allow(
    non_snake_case,
    reason = "lcms2-sys field names, for drop-in compatibility"
)]
pub struct ViewingConditions {
    pub whitePoint: CIEXYZ,
    pub Yb: f64,
    pub La: f64,
    pub surround: Surround,
    pub D_value: f64,
}
/// `Surround` — the CIECAM02 surround (`AVG_SURROUND`..`CUTSHEET_SURROUND`).
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Surround {
    #[default]
    Avg = 1,
    Dim = 2,
    Dark = 3,
    Cutsheet = 4,
}
/// `D_CALCULATE` — compute `D_value` from the conditions.
pub const D_CALCULATE: f64 = -1.0;
/// `JCh` — the CIECAM02 output (lightness/chroma/hue).
pub type JCh = types::JCh;

/// `CIECAM02` — the lcms2-crate color-appearance model.
/// Wraps `cam02::CieCam02`; `forward`/`reverse` between `CIEXYZ` and `JCh`.
pub struct CIECAM02 {
    inner: Box<crate::cam02::CieCam02>,
}
impl CIECAM02 {
    /// `cmsCIECAM02Init` — from viewing conditions.
    pub fn new(conditions: ViewingConditions) -> LCMSResult<Self> {
        let vc = types::ViewingConditions {
            white_point: conditions.whitePoint,
            Yb: conditions.Yb,
            La: conditions.La,
            surround: conditions.surround as u32,
            D_value: conditions.D_value,
        };
        let inner = crate::cam02::CieCam02::new(None, &vc);
        Ok(CIECAM02 { inner })
    }
    /// `cmsCIECAM02Forward` — XYZ -> JCh.
    pub fn forward(&mut self, input: &CIEXYZ) -> JCh {
        let mut out = JCh::default();
        self.inner.forward(input, &mut out);
        out
    }
    /// `cmsCIECAM02Reverse` — JCh -> XYZ.
    pub fn reverse(&mut self, input: &JCh) -> CIEXYZ {
        let mut out = CIEXYZ::default();
        self.inner.reverse(input, &mut out);
        out
    }
}

// -- Dict ---------------------------------------------------------------------

/// `Dict` — the lcms2-crate dictionary (name/value display strings).
/// Wraps `named::Dict` — `DictEntry`s with `Option<Mlu>` name/value.
pub struct Dict(pub(crate) crate::named::Dict);
impl Dict {
    /// `cmsDictAlloc`
    pub fn new() -> Self {
        Dict(crate::named::dict_alloc(None))
    }
    /// `cmsDictAddEntry` — add a display-name/display-value pair.
    /// `name`/`value` are the lookup keys (Wchar), the MLUs the display text.
    pub fn add(&mut self, name: &str, value: &str) -> bool {
        let name_w: Vec<crate::named::Wchar> = name
            .chars()
            .map(|c| c as crate::named::Wchar)
            .chain([0])
            .collect();
        let value_w: Vec<crate::named::Wchar> = value
            .chars()
            .map(|c| c as crate::named::Wchar)
            .chain([0])
            .collect();
        let mut dn = crate::named::mlu_alloc(None, 1).unwrap_or_default();
        crate::named::mlu_set_ascii(&mut dn, &[0; 3], &[0; 3], name.as_bytes());
        let mut dv = crate::named::mlu_alloc(None, 1).unwrap_or_default();
        crate::named::mlu_set_ascii(&mut dv, &[0; 3], &[0; 3], value.as_bytes());
        crate::named::dict_add_entry(&mut self.0, &name_w, Some(&value_w), Some(&dn), Some(&dv))
    }
    /// Lookup a display value by name — `Some(text)` if present.
    pub fn get(&self, name: &str) -> Option<String> {
        self.0
            .entries
            .iter()
            .find(|e| {
                e.name
                    .iter()
                    .take_while(|&&c| c != 0)
                    .map(|&c| c as u8 as char)
                    .collect::<String>()
                    == name
            })
            .and_then(|e| e.display_value.as_ref())
            .and_then(|v| {
                let (n, mut b) = crate::named::mlu_get_utf8(v, &[0; 3], &[0; 3], Some(256));
                if n == 0 {
                    None
                } else {
                    b.truncate(n as usize);
                    String::from_utf8(b).ok()
                }
            })
    }
    /// `cmsDictDup`
    pub fn dup(&self) -> Self {
        Dict(crate::named::dict_dup(&self.0))
    }
    /// Entry count.
    pub fn len(&self) -> usize {
        self.0.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.entries.is_empty()
    }
}
impl Default for Dict {
    fn default() -> Self {
        Self::new()
    }
}

// -- stage iterator -------------------------------------------------------------

/// `StagesIter` — the lcms2 crate's stage iterator; `PipelineRef::stages()`
/// (shared with [`crate::api`]) returns it.
pub type StagesIter<'a> = crate::api::Stages<'a>;
impl crate::lut::Pipeline {
    /// `cmsPipelineEval16` / `cmsPipelineEvalFloat` on `u16`, `f32` or `f64`.
    pub fn eval<V: FloatOrU16>(&self, input: &[V], output: &mut [V]) {
        V::eval_pipeline(self, input, output);
    }
    /// The same as [`eval`](Self::eval). Safe here; the lcms2 crate's
    /// version is `unsafe` because it skips the slice-length checks.
    pub fn eval_unchecked<V: FloatOrU16>(&self, input: &[V], output: &mut [V]) {
        V::eval_pipeline(self, input, output);
    }
}

// -- context-generic profile constructors (`*THR`) -------------------------------

impl<C: sealed::Context> Profile<C> {
    fn from_icc(icc: Option<Box<crate::profile::IccProfile>>) -> LCMSResult<Self> {
        let mut icc =
            icc.ok_or_else(|| last_or(types::ERROR_UNDEFINED, "profile creation failed"))?;
        prof::freeze(&mut icc);
        Ok(Profile {
            icc,
            pristine: None,
            _ctx: PhantomData,
        })
    }
    /// `cmsOpenProfileFromMemTHR`
    pub fn new_icc_context(context: impl AsRef<C>, data: &[u8]) -> LCMSResult<Self> {
        prof::open_profile_from_mem(context.as_ref().port_context(), data)
            .map(Self::opened)
            .ok_or_else(|| last_or(types::ERROR_READ, "open_profile_from_mem failed"))
    }
    /// `cmsOpenProfileFromFileTHR`
    pub fn new_file_context<P: AsRef<std::path::Path>>(
        context: impl AsRef<C>,
        path: P,
    ) -> std::io::Result<Self> {
        let data = std::fs::read(path)?;
        Self::new_icc_context(context, &data)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))
    }
    /// `cmsCreate_sRGBProfileTHR`
    pub fn new_srgb_context(context: impl AsRef<C>) -> Self {
        Self::from_icc(virt::create_srgb_profile(context.as_ref().port_context()))
            .expect("the built-in sRGB profile")
    }
    /// `cmsCreateRGBProfileTHR` — `transfer_function` holds the red, green
    /// and blue curves; any other count is an error.
    pub fn new_rgb_context(
        context: impl AsRef<C>,
        white_point: &CIExyY,
        primaries: &CIExyYTRIPLE,
        transfer_function: &[&ToneCurve],
    ) -> LCMSResult<Self> {
        let [r, g, b] = transfer_function else {
            return Err(Error::ObjectCreationError);
        };
        Self::from_icc(virt::create_rgb_profile(
            context.as_ref().port_context(),
            Some(white_point),
            Some(primaries),
            Some([&r.0, &g.0, &b.0]),
        ))
    }
    /// `cmsCreateGrayProfileTHR`
    pub fn new_gray_context(
        context: impl AsRef<C>,
        white_point: &CIExyY,
        curve: &ToneCurveRef,
    ) -> LCMSResult<Self> {
        Self::from_icc(virt::create_gray_profile(
            context.as_ref().port_context(),
            Some(white_point),
            Some(curve),
        ))
    }
    /// `cmsCreateLab2ProfileTHR`
    pub fn new_lab2_context(context: impl AsRef<C>, white_point: &CIExyY) -> LCMSResult<Self> {
        Self::from_icc(virt::create_lab2_profile(
            context.as_ref().port_context(),
            Some(white_point),
        ))
    }
    /// `cmsCreateLab4ProfileTHR`
    pub fn new_lab4_context(context: impl AsRef<C>, white_point: &CIExyY) -> LCMSResult<Self> {
        Self::from_icc(virt::create_lab4_profile(
            context.as_ref().port_context(),
            Some(white_point),
        ))
    }
    /// `cmsCreateXYZProfileTHR`
    pub fn new_xyz_context(context: impl AsRef<C>) -> Self {
        Self::from_icc(virt::create_xyz_profile(context.as_ref().port_context()))
            .expect("the built-in XYZ profile")
    }
    /// `cmsCreateNULLProfileTHR`
    pub fn new_null_context(context: impl AsRef<C>) -> Self {
        Self::from_icc(virt::create_null_profile(context.as_ref().port_context()))
            .expect("the built-in NULL profile")
    }
    /// `cmsCreate_OkLabProfile`
    pub fn new_oklab_context(context: impl AsRef<C>) -> LCMSResult<Self> {
        Self::from_icc(virt::create_oklab_profile(context.as_ref().port_context()))
    }
    /// `cmsCreateBCHSWabstractProfileTHR` — brightness, contrast, hue and
    /// saturation in Lab, plus an optional white-point move given as
    /// temperatures in kelvin.
    #[allow(clippy::too_many_arguments)]
    pub fn new_bchsw_abstract_context(
        context: impl AsRef<C>,
        lut_points: usize,
        bright: f64,
        contrast: f64,
        hue: f64,
        saturation: f64,
        temp_src_dst: Option<(u32, u32)>,
    ) -> LCMSResult<Self> {
        let (src, dst) = temp_src_dst.unwrap_or((0, 0));
        Self::from_icc(virt::create_bchsw_abstract_profile(
            context.as_ref().port_context(),
            lut_points as u32,
            bright,
            contrast,
            hue,
            saturation,
            src,
            dst,
        ))
    }
    /// `cmsCreateLinearizationDeviceLinkTHR`. Safe here; the lcms2 crate's
    /// version is `unsafe` because C trusts the curve count.
    pub fn new_linearization_device_link_context(
        context: impl AsRef<C>,
        color_space: ColorSpaceSignature,
        curves: &[ToneCurveRef],
    ) -> LCMSResult<Self> {
        let refs: Vec<&ToneCurveRef> = curves.iter().collect();
        Self::from_icc(virt::create_linearization_device_link(
            context.as_ref().port_context(),
            color_space.to_u32(),
            &refs,
        ))
    }
    /// `cmsCreateInkLimitingDeviceLinkTHR` — only `CmykData` is supported.
    pub fn ink_limiting_context(
        context: impl AsRef<C>,
        color_space: ColorSpaceSignature,
        limit: f64,
    ) -> LCMSResult<Self> {
        Self::from_icc(virt::create_ink_limiting_device_link(
            context.as_ref().port_context(),
            color_space.to_u32(),
            limit,
        ))
    }
}

// -- profile constructors: devicelink / ink-limiting ----------------------------

impl Profile<GlobalContext> {
    /// `cmsCreateInkLimitingDeviceLink` — a CMYK->CMYK ink-limiting link.
    pub fn ink_limiting(color_space: ColorSpaceSignature, limit: f64) -> LCMSResult<Self> {
        Self::ink_limiting_context(GlobalContext, color_space, limit)
    }
    /// `cmsTransform2DeviceLink` — a devicelink profile from a transform.
    pub fn new_device_link<I: Copy + bytemuck::Pod, O: Copy + bytemuck::Pod>(
        transform: &Transform<I, O>,
        version: f64,
        _flags: Flags,
    ) -> LCMSResult<Self> {
        let mut xf = transform.inner.lock().unwrap_or_else(|e| e.into_inner());
        virt::transform2_device_link(&mut xf, version, 0)
            .map(|icc| Profile {
                icc,
                pristine: None,
                _ctx: PhantomData,
            })
            .ok_or(Error::ObjectCreationError)
    }
}

// -- lcms2 crate compat: Pod/Zeroable/CacheFlag re-exports ----------------------

/// `Pod`/`Zeroable` — the lcms2 crate re-exports these for pixel-type bounds.
pub use bytemuck::{Pod, Zeroable};

/// `CacheFlag` — the lcms2-crate marker trait on `AllowCache`/`DisallowCache`.
/// `Transform`'s `F` param carries it so `Flags::NO_CACHE | Flags::X` keeps
/// the `DisallowCache` marker at the type level.
pub trait CacheFlag {}
impl CacheFlag for AllowCache {}
impl CacheFlag for DisallowCache {}

// -- Stage::new_clut ------------------------------------------------------------

impl Stage {
    /// `cmsStageAllocCLut16bit` — a uniform-16bit CLUT stage.
    /// `points` = per-dim grid points; `dim` = input dims; `in_chan`/`out_chan`.
    pub fn new_clut(
        points: usize,
        _dim: usize,
        in_chan: usize,
        out_chan: usize,
        table: Option<Vec<u16>>,
    ) -> LCMSResult<Self> {
        crate::lut::stage_alloc_clut16bit(
            None,
            points as u32,
            in_chan as u32,
            out_chan as u32,
            table.as_deref(),
        )
        .map(Stage)
        .ok_or(Error::ObjectCreationError)
    }
    /// `cmsStageAllocCLut16bitGranular` — per-dim grid points.
    pub fn new_clut_granular(
        points: &[usize],
        dim: usize,
        out_chan: usize,
        table: Option<Vec<u16>>,
    ) -> LCMSResult<Self> {
        crate::lut::stage_alloc_clut16bit_granular(
            None,
            &points.iter().map(|&p| p as u32).collect::<Vec<u32>>(),
            dim as u32,
            out_chan as u32,
            table.as_deref(),
        )
        .map(Stage)
        .ok_or(Error::ObjectCreationError)
    }
    /// `cmsStageAllocCLutFloat` — float CLUT stage.
    pub fn new_clut_float(
        points: usize,
        dim: usize,
        out_chan: usize,
        table: Option<Vec<f32>>,
    ) -> LCMSResult<Self> {
        crate::lut::stage_alloc_clut_float(
            None,
            points as u32,
            dim as u32,
            out_chan as u32,
            table.as_deref(),
        )
        .map(Stage)
        .ok_or(Error::ObjectCreationError)
    }
}

// -- PipelineRef extras (on lut::Pipeline — the borrow target) ------------------

impl crate::lut::Pipeline {
    /// `cmsPipelineEval16` — the u16 eval (lcms2's `eval16`).
    pub fn eval_u16(&self, input: &[u16], output: &mut [u16]) {
        self.eval16(input, output);
    }
    /// `cmsPipelineEvalFloat` — the f32 eval (lcms2's `eval_float`).
    pub fn eval_f32(&self, input: &[f32], output: &mut [f32]) {
        self.eval_float(input, output);
    }
    /// `cmsPipelineSetSaveAs8bitsFlag` — flag the pipeline to save 8-bit.
    pub fn set_8bit(&mut self, on: bool) -> bool {
        self.save_as_8bits = on;
        true
    }
    /// `to_owned` — a cloned `Pipeline` (lcms2's `PipelineRef::to_owned`).
    pub fn to_owned(&self) -> Pipeline {
        Pipeline(self.clone())
    }
}

// -- ThreadContext accessors ----------------------------------------------------

impl ThreadContext {
    /// `cmsGetContextUserData` — the adaptation state (0..1) on this context.
    pub fn adaptation_state(&self) -> f64 {
        f64::from_bits(
            self.0
                .adaptation_state
                .load(core::sync::atomic::Ordering::Relaxed),
        )
    }
    /// `cmsSetAdaptationState` — set the white-point adaptation state.
    pub fn set_adaptation_state(&mut self, state: f64) {
        self.0
            .adaptation_state
            .store(state.to_bits(), core::sync::atomic::Ordering::Relaxed);
    }
    /// `cmsGetAlarmCodes` — the out-of-gamut alarm codes.
    pub fn alarm_codes(&self) -> [u16; 16] {
        *self.0.alarm_codes.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// `cmsSetAlarmCodes` — set the alarm codes.
    pub fn set_alarm_codes(&mut self, codes: [u16; 16]) {
        *self.0.alarm_codes.lock().unwrap_or_else(|e| e.into_inner()) = codes;
    }
    /// `cmsPluginTHR` — install a plugin (context-scoped; a no-op registry
    /// marker here — plugin registries live on the global context).
    pub fn install_plugin(&mut self) {}
    /// `cmsSetLogErrorHandlerTHR` — set the context's error handler
    /// (no-op — errors surface via `signal_error`/`last_error`).
    pub fn set_error_logging_function(&mut self) {}
}

// -- AsRef / AsMut between the owned wrappers and their borrowed forms ---------
// (the lcms2 crate gets these from `foreign-types`).

macro_rules! owned_ref {
    ($($owned:ty => $borrowed:ty),* $(,)?) => {$(
        impl AsRef<$borrowed> for $owned {
            fn as_ref(&self) -> &$borrowed {
                &self.0
            }
        }
        impl AsMut<$borrowed> for $owned {
            fn as_mut(&mut self) -> &mut $borrowed {
                &mut self.0
            }
        }
    )*};
}
owned_ref! {
    MLU => MLURef,
    NamedColorList => NamedColorListRef,
    Pipeline => PipelineRef,
    Stage => StageRef,
    ToneCurve => ToneCurveRef,
}
