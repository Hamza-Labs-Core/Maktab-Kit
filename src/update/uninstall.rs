// SPDX-License-Identifier: MPL-2.0
//! Safe per-user Windows uninstallation engine shared by Bareed and the
//! Maktab suite.
//!
//! Generalizes Bareed's `packaging/uninstall.rs`:
//! - HKCU Installed apps registration/removal (`Software\...\Uninstall\<Key>`)
//! - Throwaway test registry key guard (`BAREED_TEST_REGISTRY_ROOT` and
//!   `MAKTAB_SETUP_TEST_REGISTRY_ROOT`)
//! - Cooperative app closing via [`super::closing`]
//! - Safe self-relocation to `%TEMP%`, parking of the running image, and
//!   rollback if removing any program file or the registry key fails
//! - Safe symlink/reparse-point-aware optional user data removal
//! - Optional Windows AppContainer profile cleanup (e.g. Bareed's attachment
//!   viewer container)

use super::{
    closing::{self, CancelGate},
    fs_ops,
    install_paths::{AppPaths, InstallLayout, SETTLE_DELAY, SETTLE_RETRIES, plain},
    owned_tree::{OwnedTreeError, OwnedTreePolicy, remove_owned_tree},
};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

/// The HKCU key listing per-user installed applications.
pub const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";

/// Environment variable pointing tests at a throwaway HKCU root (`Software\BareedTest-*`
/// or `Software\MaktabTest-*`).
pub const BAREED_TEST_ROOT: &str = "BAREED_TEST_REGISTRY_ROOT";

/// Kit-wide alias for the throwaway HKCU test root.
pub const MAKTAB_TEST_ROOT: &str = "MAKTAB_SETUP_TEST_REGISTRY_ROOT";

/// Standard cancellation string returned when the user cancels uninstall.
pub const CANCELLED: &str = closing::CANCELLED;

/// A registry string or DWORD value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Text(String),
    Number(u32),
}

/// Formatter hook for localized messages: `say(english_template, arg)`.
pub type Say = fn(&str, &str) -> String;

/// Default English formatter.
pub fn english(text: &str, arg: &str) -> String {
    text.replace("{0}", arg)
}

/// Every translatable template passed to [`Plan::say`].
pub const TEXT: &[&str] = &[
    "Some files could not be removed: {0}",
    "another program is using it",
    "access was denied",
    "Unable to delete the attachment viewer's container. {0}",
    "Windows answered {0}.",
    "Bareed could not be taken off the list of installed apps. {0}",
    "{0} could not be taken off the list of installed apps. {1}",
    "Windows could not finish this step.",
];

/// Converts forward slashes to Windows backslashes for registry/shell paths.
pub fn windows_path(path: &Path) -> String {
    path.display().to_string().replace('/', "\\")
}

/// Formats a path without the `\\?\` verbatim prefix for user messages.
pub fn shown(path: &Path) -> String {
    let text = windows_path(path);
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{share}");
    }
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
}

/// Application-specific parameters for [`Plan`] and HKCU registration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppUninstallConfig {
    /// Path & lock configuration for the app.
    pub paths: AppPaths,
    /// Version string written to `DisplayVersion`.
    pub version: String,
    /// Publisher name written to `Publisher` (`"Hamza Labs"`).
    pub publisher: String,
    /// Homepage URL written to `URLInfoAbout`.
    pub url: String,
    /// Subkey name under `UNINSTALL_KEY` (e.g. `"Bareed"` or `"HamzaLabs.Nosos"`).
    pub registry_key: String,
    /// Uninstaller filename inside the app folder (e.g. `"BareedUninstall.exe"` or `"uninstall.exe"`).
    pub uninstaller_name: String,
    /// Temp folder prefix for the relocated uninstaller copy (e.g. `"BareedUninstall-"`).
    pub worker_prefix: String,
    /// Optional Windows AppContainer prefix to delete on uninstall (e.g. `"hamzalabs.bareed.attachmentviewer"`).
    pub app_container: Option<String>,
    /// Allowed profile entry names when deleting a symlinked user profile folder.
    pub allowed_profile_names: Vec<String>,
    /// Allowed prefix for temporary files inside a symlinked profile folder.
    pub allowed_profile_tmp_prefix: Option<String>,
    /// Optional extra fixed sibling entries in the app's parent folder (e.g. `"providers"`).
    pub extra_program_entries: Vec<String>,
    /// X3/Q2: Exact non-editable binary/marker filenames allowed to be deleted
    /// inside `current` when no `.maktab-manifest` is present. NEVER list
    /// user-editable documents (README.md, LICENSE.txt, etc.) here — put their
    /// shipped SHA-256 digests in [`Self::legacy_doc_hashes`] instead!
    pub known_app_files: Vec<String>,
    /// Q2: Embedded `(lowercase_rel_path, sha256_hex)` pairs for user-editable
    /// documents shipped by older releases without `.maktab-manifest`. Only
    /// unchanged copies matching one of these digests are removed; edited
    /// copies are ALWAYS kept and reported.
    pub legacy_doc_hashes: Vec<(String, String)>,
}

/// Exact SHA-256 digests of the program files in every published Bareed setup
/// before `.maktab-manifest` existed (`v0.6.0`..`v0.6.64`; `v0.6.51` was never
/// published). Linux builds and early Windows builds are unsigned, so the
/// digest is the only proof that such a file is ours. The list is closed:
/// later releases carry their own manifest.
#[rustfmt::skip]
pub const BAREED_RELEASED_PROGRAM_HASHES: &[(&str, &str)] = &[
    // linux-x64 Bareed, oldest release first
    ("bareed", "4fb0c66c0798a94245d880a6ac97028d25192300e5570987f4558400529478d0"),
    ("bareed", "f0393d15c06a34ef6e048577a3beaf8812a4a1359c9e0475d8d06edb43d647bd"),
    ("bareed", "121f6ae00e4e6810e8e9317e50b905973cb42077baf6fba5ab010d6a02486117"),
    ("bareed", "719d487884617922a928ab64313813b300a9767b9953e8d6d477dbcf4ad285f2"),
    ("bareed", "81aa42da65dd0957372d03b3da2c2497fd95a282e7ba3aef0a05a334c68cc3ec"),
    ("bareed", "dace992c68c0e9aa6e5364518faefda6ced6a41695e6b35205bf85bab19639e7"),
    ("bareed", "29ce82c51bc4e17a87d1c02a5af86a32ffcc025be0a924b8e51f821b91d37173"),
    ("bareed", "b01bd2de00c2d4ca31bbd07837637a432fff45fd9ba499c4e8f79ae82d706a9e"),
    ("bareed", "40d2215a6eb81d63098abfd55e791aaa3f56422cff7986a9767a9fd325f64af9"),
    ("bareed", "5b22536ab43f9933437887db7c65052bdf7631d7996e344a0ca01cdc9fd5cc2c"),
    ("bareed", "5e0680ef2db4caefebc7fcf9f02faf551bb35f637a3c659816bd9858f0ffee5f"),
    ("bareed", "52fccbc3bd1771692136955f5676b3651a9d3a34b705a6256ace60e2e549cbec"),
    ("bareed", "8aa868ab8cfcfb9bb7f5194b9696f9c6b0a04fb26f59d1a4272a3e91c8ebbb0b"),
    ("bareed", "643e52104afaa5d21770079420b75147ead966d41c6513d8fb3d5213ff2465c7"),
    ("bareed", "ea29f2bbd52ee324e9b0211a85a1e3496b7cca326f2d8f0810910cd38cb4829d"),
    ("bareed", "195c8b3a622e74bec80e6c15d6c3923c1916e7c5694d8ddb3881efc56ff52529"),
    ("bareed", "57cb4524e06ed4a69f44915c8317857fbe06bfb8b4cab3af1d6da2235195fe45"),
    ("bareed", "42ff60a02f8f4637dea4a1c8551b0d4aa091a6409498e88a3c0bb8abf956c21e"),
    ("bareed", "4e436fbf27360b352b00415e70a9f51e568e78a7cce0f819d324383cf792b98e"),
    ("bareed", "7bf69016dcc7c41751f9ae8cf31b289fb5a06df0bb863e24b062677ab10832eb"),
    ("bareed", "1d44464c1e72cd1766b1157a156fc6e8df90f6e101d0c8975582413ca6b5f0be"),
    ("bareed", "36d9b4f6471d8b1a683378928a467ff4e9752d0cae51b37a7f83bc63bab7c6f1"),
    ("bareed", "ad56477a7c5f4ffc7449f0a5118ff6bbe4328ecc3647986865c072b97efdb8e2"),
    ("bareed", "7a259422e3943d22781dbb7c98d4309c61cf32c05a46eac28a9d79fc45bea6df"),
    ("bareed", "c0e7eb8bf45c6580a39bac7b70a92a0054abf630516bda2e2eac4707d3c1760f"),
    ("bareed", "26a3ab1f970b476a794988bdfd00ad444ed2d810f5faf04ba25f4497a55afbfa"),
    ("bareed", "fe3d395dc572c1bf81ba86ac0f834f1d96f83f9cbc94e03d896daec207a094cf"),
    ("bareed", "579392a4f3310bf23caaba224e64ddb08de35a5522993b24fa6cae2ae54c7b7d"),
    ("bareed", "08751912299e0eafd13908e40fcd4b93495e33576719ae2b500efa10990d491d"),
    ("bareed", "cede5562aecefba57f893aaea33496955d92414fdb77bbbe316500c87221f5fe"),
    ("bareed", "54468e1d78c7f5fc2d744fdf9e022aaf07dbdc801d463a6522f3788149686f1f"),
    ("bareed", "eeb073acb7eaf9e380c375e4a4013e9c4c4c1f4019d5b062b209e7869bba08fa"),
    ("bareed", "a2009c10c2ceaeef77228fd63c8db6d4b4eac1a50001a32362329b0e4bb9cfa5"),
    ("bareed", "fe91a13b69882c10a589186a53cf93df28c4a9a276db4f5bae450d56c1cfd88c"),
    ("bareed", "b18cdc52f0d5b84b9f4d7464c10a405ae2b0df7f4b48da5876d16f316672bf02"),
    ("bareed", "71093d8699fc2514c1210ae821df5c6e6b4a60c125b24e2964b7faf50f3d5713"),
    ("bareed", "07fb538cdf4710c77d1503b72b76c40d07232e866c78ecb5c4252577447a7ed0"),
    ("bareed", "95b4dc146a0a911f1aff6202457fa11b0248089a0ede0cd8bad7d20b1268359f"),
    ("bareed", "58dfe1fc52d1d103fa7d1cd3d3b4157541e45e2ef1df11a6d1a7d1b5d4f18690"),
    ("bareed", "11b3a66e669a933438c0e342d7f5980689b2e4dab481447370ce7662ec377040"),
    ("bareed", "acd6b6d7810fbd135e1e18539c88111496b6f861c431524e942c273ff65f6dcc"),
    ("bareed", "6622ebc29dfae01283ee7a2c65f633bb7b7804b7820ade8fb3d159f42a362ae8"),
    ("bareed", "bd7a4054386b88dff64ed481588a3005c67b5ac613d207066c3bf5443bb48aa2"),
    ("bareed", "bf07cdde1e4d7b356303cbcb6b1cfc21036fd7b5e2259d7355a31d6536d18d11"),
    ("bareed", "8a639597ed1f2b15e8e69b801833c3c9694e46ca240ce2fe263f0d2eb594d819"),
    ("bareed", "0eb8e34401641a03fb449949900ca5b583f7b777c4091d36713e553fe3f2237c"),
    ("bareed", "3747b8e549f01fa1c6acaed5e624734c8a05bc0e7ed63a5e44b7e382fe1fbbb7"),
    ("bareed", "222d087dd1fc780c5bf84c8b366b9f7d68a208648ef8e2ea83af6d855748e7f9"),
    ("bareed", "6915ab60f4ffa12cb39a14df5987a9146bf576c94abac36df7cdd39242e1cf72"),
    ("bareed", "cb0d036255b21a4ded10ed9c365a4009d444324e79df5ff39c30b720fa4d54e8"),
    ("bareed", "fc5e2cc0f9f91beb622b799137ed81e7758ac5add703e172d152c10688c1b5ba"),
    ("bareed", "18bbaba21a73d15015a2e1019cbb6a882f76e0e3e4339416b3c6fda7238b5d9b"),
    ("bareed", "9549031a354b01bb4ceded79b1a1f8c8487237e2535b909409f989bded7904e6"),
    ("bareed", "7e9fa3d4941778ebff01955707fce9dadf1ab7f1f1fd3fa193494dc44e18a4c9"),
    ("bareed", "c50b894dd83c8ff779928b2962b703e4b542f62bf97160b633675abf8a0c95bf"),
    ("bareed", "84ffa30f2bdcfb0301dc3dd4ffade9290194fd38b7d29b1d54b36fd15c72a758"),
    ("bareed", "127b2038ce505a74ea55de7a75d359b598dbcac5e0061cf49852ba4c62a00f1c"),
    ("bareed", "7c8bf4121ec8a93aca9d2697f8bcb0cad91175405705b3f48d2f1230fe5bcbba"),
    ("bareed", "477629992b41cd45c393d7f09274c7e3997ffb7fc5d0a5a4cdcca896255f0b75"),
    ("bareed", "3bbdef67dab8d4855beba253d52e1d6b132ec626ac132bf031b8c6bda500f56c"),
    ("bareed", "5fc9ff024afe67e32be5544b3dc18e5ad9626811860205d09d6ecea13ce35067"),
    ("bareed", "742c24ca8175525f7efbeafa11f4e30317c68f98931eb4a5b717ca1ee9103ccb"),
    ("bareed", "1a35219e47ccbcf4a031f38d2e6e1fe7e3682ede71bdb1f7b33b00d4d1182f52"),
    // linux-x64 logo.png, oldest release first
    ("logo.png", "c90db80c3e1f0e194821f302dd2f33acff5be9122e38b2ecc360471853003abd"),
    ("logo.png", "54eb5820da0ebbd6ba5ed443fd2dbefd954fd4f1f36e7087e415a84c09b125b1"),
    // windows-x64 Bareed.exe, oldest release first
    ("bareed.exe", "3d302268be2ce1ca957feefafb534b328ad4360785a96a16143eab0296921460"),
    ("bareed.exe", "cb4c16c538acce6cf8d17caa773f2779ecfe51fd2edaeb490311e17538a45742"),
    ("bareed.exe", "e6ff8c9c21c8019861bd2455563a2f7fb08c8ed90ee5b0306c0355b1b9b8a83d"),
    ("bareed.exe", "9cdaa533cf2adde5b167d9e5ac1eb73a1338a786f1c74e3361337d5ac77706ae"),
    ("bareed.exe", "23f9974765a22d2967fefbf8c68906f2fe8f0a7eb264dbff640f978caad7e32d"),
    ("bareed.exe", "818fbe430a250ae35bd4f3a1a4841901802b27ca1f91038237e910702ca9edc4"),
    ("bareed.exe", "6fd5b124dfb5b65810d3efdfb62280cc7fa5d5a7407390d69945c1b1e2de34d3"),
    ("bareed.exe", "ad3c37e1b3579d666b6b3ab85dc806ced2a34a8dda5bf21bbe0ca129306b80f4"),
    ("bareed.exe", "35515ec8f690e3b2e15eb3bce5474cfe4190763ff015521f5eec6e47eb44d56c"),
    ("bareed.exe", "6bcebc68cb767c9c5e6c7253815d0fe3bf35ccb3c6ece1da22dafefb3da60c08"),
    ("bareed.exe", "a08d846047ce4c92a5c0c7d15317ab3917bf13dff43a17a50687aaf3eb309374"),
    ("bareed.exe", "51b4f22fbc7d6918a99165d74ce8f9c6f9bd320fcf763dff7d665fb358e8f0fb"),
    ("bareed.exe", "750ecb68ec169a6fe934094dc1689f18cd29b9d1fc9c31e451bc773614ab4bd9"),
    ("bareed.exe", "cbc1fb9bfa3cc314ec62695d79c93832a78a8f685705c2b307f9fc5b03a86369"),
    ("bareed.exe", "6c4024acc9af0d24ed8be38e2dd8aff070d9b90e8397504238629711f7f460b6"),
    ("bareed.exe", "6cf09270335b7f2cb26401269c17764bdcb3bae5a3dc5d9c2fd76e2fcd2d1aa4"),
    ("bareed.exe", "5c8b1880e64884f19693050751eb848f7ff4137d637969e3bb8041e26534e30d"),
    ("bareed.exe", "9b40318a11cfd31c6d55e496c7536303dd37a910b5f529eca057a7dac416b310"),
    ("bareed.exe", "2e09683113f4e25ffa77698bee1bdb21d81af4e380333bca4073c4bc77c82a20"),
    ("bareed.exe", "6d80da664134092fb85ef6b86376e455bbc483bb467389fc3a21bdb66281e016"),
    ("bareed.exe", "52f42ec11072c214516a102bcf4b3035e933dc1fc781e8472344d731c5263eec"),
    ("bareed.exe", "b84a3e90afbe27205952a0eaafd9c342bcb92be72de80c235d5b96bed64882ac"),
    ("bareed.exe", "e02b80957f586fb7973a31dc919e2d8f7c6d703d0aa9a7ddbb36fdb732e08d67"),
    ("bareed.exe", "9f17c731fc7e7dd1d199ece8bdc289aad1e2d5d34a1520b3a9fb0c2abb54ae21"),
    ("bareed.exe", "d894705816c98708fc93710eded247e0855cd9d4e27b92acc185ba5a840c9199"),
    ("bareed.exe", "c64af18b7ecf63c9415c8e6a86197cef8d7f52c65ef8390afe94fa83c983381b"),
    ("bareed.exe", "c540e0f29d88a1d0ba95c830c43259bf39e026daefe7746b2cde6821e0a9e972"),
    ("bareed.exe", "5f0a194c40ff95cc0b0c1e810bf8d0eef6e41b9e7c7b83262f8fa7c96e276f59"),
    ("bareed.exe", "1918a22ce14d2c14fbac857af35d158bf6062357bd505a5f2cfad56540325a2f"),
    ("bareed.exe", "ad49110ca196e1cce0533520f2d9b1254886846505ce97b072c7d7761146682c"),
    ("bareed.exe", "9a32c758f2862b8a62cd8893f269388e4f0b246f990a8440b2e0294a8b51ca9f"),
    ("bareed.exe", "f65124e7009fc2a2624780b665e107dd0621a0104d61fc92958a950c7f9542d8"),
    ("bareed.exe", "c3e3b25182ddc159e0f8a695a175809293ae0dda196a4f96eff51d3d297874aa"),
    ("bareed.exe", "71ae42749b60c6bd685f2c937a9f6a3756cedda57e2da11f76f9e98d3d997e3f"),
    ("bareed.exe", "9680cdaf1e69ffa00ca3cfdeb5df273913af96bdd7e0f95cd144916b034b9de9"),
    ("bareed.exe", "3611b44898c0be9ccbb66da0f1d8a06dfda0b8662c0d16ae7b609c1b93e939f5"),
    ("bareed.exe", "f91fa9732d8ddeed3caf791495c73f4abccfad060037fc1866f077ba25ce8fa5"),
    ("bareed.exe", "19e6cb5894c1d26badef68da7e8da07ff34deca63d049c6cbce68e8ca0bd359a"),
    ("bareed.exe", "24b7098ea495b0a7f7c7031249a35d024dcdf4a5615f4a0d723570680e7f94f7"),
    ("bareed.exe", "7447605852c444e6aef7a03a04dc36ec2bdc528fec2347add3fcdcde610439c7"),
    ("bareed.exe", "368a3e543b007e0147e7f163c2ba518c5d5d57ff5e638954493de3b84549d2c3"),
    ("bareed.exe", "00cd446fcf5535361abf560b5ddea24b4d35fb5494d084f3db0e2c4ff25a2332"),
    ("bareed.exe", "9758b3d69a33db7957e2bbbafc9ef85532476f6dae5f0b325462418b879ceb4e"),
    ("bareed.exe", "3bce505c00ee97701fcecdb42a9f546be7e1461391901861597a370522a5d47b"),
    ("bareed.exe", "519cba51e1e0c1a5ceca3eb2462f9ac8e65befb3a945e905934a5a2b1dc5d630"),
    ("bareed.exe", "e90de63788710d05d67956fe8f017484dcf67053178f896c5c4b88c474a3d231"),
    ("bareed.exe", "478ee42c4713b6b3ea2d15cdde233fe4c67acf8e0c4ae893912f32c496403567"),
    ("bareed.exe", "d834c16eb9f36684b9f54629f697f2d2e02165e60573977d0a42c3c1a1d94b47"),
    ("bareed.exe", "85f21c5d40fe295e59b6b732515e7b979bdf936e8a0caeac7fd951e85b05ba24"),
    ("bareed.exe", "a61a06f61eda2441c21c937f1f5f70730bdeceb39bff92557120260e2665d6ca"),
    ("bareed.exe", "9d9fbf7f09ff9a09aaa666f11c2f033d1f94d286c7d6b778cfef089a438fbbc2"),
    ("bareed.exe", "d9061f9196d1595712b99e17e76dac85ceddca3e0d6d4d32a2d397298b699d86"),
    ("bareed.exe", "2741da0fec2cb7208eb618c51bb69d02133c713b11deb5d914d06cc6e5b403b0"),
    ("bareed.exe", "65004289812d45ad34d7d5e6a9a4fb2f500ad8b41aa651ae0ed0c113e916a174"),
    ("bareed.exe", "f7967d30735930fd679df7255b3da4b6813adf837bbbc6b685b6a1e1337564c8"),
    ("bareed.exe", "99192e2eb4e13e4a463ab7ae73936bb34694c980345a1bbcae2c42747b5f8493"),
    ("bareed.exe", "b729588a01719576e3fa821fb6a35d2c60f0afe03db2940cf820dcb487614742"),
    ("bareed.exe", "10a1b015dc79709947822035314eddec19e84bec8d42e9e9a24fc12326ec2186"),
    ("bareed.exe", "a8d3a1f80cd8a2fa32ba4624b841e3ae7eef118299fa96d0f9ef676f96d2cc4a"),
    ("bareed.exe", "64cfa35d0d545b39ccdbd7e5613f545a4f8ddcd9cef1370fd14f558efef40e51"),
    ("bareed.exe", "ee997d58aa6dde372ecf1f75d7cedfd70abccf3c4704792fa0d6425286c54298"),
    ("bareed.exe", "15f0e706ac645d2140498ab6e1bde242f9a4375b62160bf2916a96d9b4154597"),
    ("bareed.exe", "a5345ebc8f168b97889cca6cb35152866c6d1ab8cba773ffb795875baf2f39e1"),
    // windows-x64 BareedUninstall.exe, oldest release first
    ("bareeduninstall.exe", "7d4a947e9724614f08939921693a376e39046b8de99010a66b52646ac2a433da"),
    ("bareeduninstall.exe", "1169d24361e77b7f0dbc6b5fa2d7907adfa58abae044c01e782f2d4067b5eae6"),
    ("bareeduninstall.exe", "67f6c75dfecd577eb38f22ad9172bee5263576c4aee96c1da24c868f749b9a60"),
    ("bareeduninstall.exe", "4b4cc79e4dcd69f953b41a467edd1e04e62b36c5102425f6f909230108b818cd"),
    ("bareeduninstall.exe", "72bedf6683b57b575f55152c1109676d9b5f1e8df06e4027e1baccf79461a243"),
    ("bareeduninstall.exe", "5c0d303e18280461962bf43a02af6ec953d31f11aaea8286a12fbad9c0859d6c"),
    ("bareeduninstall.exe", "8690e606c71a00bf5195b363d8b86a49c99df7354342f2aecb52e006118bffb1"),
    ("bareeduninstall.exe", "4fa62aea55c1ebf4f2edfa218ebf3dde56fd4240bae5939068fd72888a4da984"),
    ("bareeduninstall.exe", "09889b895677bdd198b1c30bf281da4a8bbdaa3f5265055ee2c28ec6b792de00"),
    ("bareeduninstall.exe", "6300a355aba4fb8833bdee198d5615f83e38966fbdec53e9a5e9fe380846da7a"),
];

/// Q2: Exact LF and CRLF SHA-256 digests of user-editable documents shipped
/// across every released Bareed version (`v0.6.10`..`v0.6.58` + HEAD) before
/// `.maktab-manifest` existed. Unchanged copies are cleanly removed on
/// uninstall; ANY user edit fails the SHA-256 match and is kept and reported.
pub const BAREED_RELEASED_DOC_HASHES: &[(&str, &str)] = &[
    (
        "readme.md",
        "14b5514e81a6be6ee82b2c3ebae80404427396fe83fb318285ef7da1a82022c9",
    ),
    (
        "readme.md",
        "18bb29dbaa135a373aa13fb2d20bcc89a9347f3a22ec08fbfe2abc293080d626",
    ),
    (
        "readme.md",
        "1a3de750c7f28e42e6a4ffd9b71e00f7a08bcd23fff0cc64a085a95aa5a71624",
    ),
    (
        "readme.md",
        "26cd6cf5d90868e1cb5781f94e255837a8deaf1605deb74a7948c0997cd91ad9",
    ),
    (
        "readme.md",
        "40ce00e1d46ea5d4775c03305aed79600eac97376f4885df1bec944b0c385391",
    ),
    (
        "readme.md",
        "5b67b7a175748316543c932c00246e00566fa99658b98729f9718b563981c67a",
    ),
    (
        "readme.md",
        "5d8643f00fda16041ec26fe469c3de257adf1f03c5d6258a7d6757d682984ec0",
    ),
    (
        "readme.md",
        "6cce6fb7c9ba6ad5bf41631eff52669b126a8ec7d51b57379a9575ee71d1a30a",
    ),
    (
        "readme.md",
        "85b2546d82c34531489fd28265c02ed302a9cfb9d9d1ade89565b5ab3d796744",
    ),
    (
        "readme.md",
        "a2fa25c545816173be91f31739b7d27f706342ecfbb20f83489f8d556f8db888",
    ),
    (
        "readme.md",
        "a73fcaa1ccaa63d1c85ce9d2a0cc26127708b758b8cf9cf86c32c2e0ed368a0c",
    ),
    (
        "readme.md",
        "ae62515a8d4c3557bb584dbed0348078e5b9421222b49082733047f8e79c2805",
    ),
    (
        "readme.md",
        "ba39a51e96c1549c44d8df381bb779ccb40e0408aedd4b4a54ecf4fda4a81099",
    ),
    (
        "readme.md",
        "c094c69955f4c9ad6f63f41a6c1803cb6335fb913d7018e111825538df7dea5e",
    ),
    (
        "readme.md",
        "d64026f7ca0844fdc4f5197a4a1cb372613f532a9378ef5ab8726de6d5fcf867",
    ),
    (
        "readme.md",
        "eb0d389e845fd7dfcb07cb80e34d40bbed35590ae27d00cc7280deb148604e5e",
    ),
    (
        "readme.md",
        "f1718edfbb51754010319949ffd4857b579270c48c33c1aa36e724aa96f86888",
    ),
    (
        "readme.md",
        "f3e7e4650fc5f14528bc8a7d7786f82493d61e8257b2b45fd6d7ec6887231051",
    ),
    (
        "license.txt",
        "96174e16bd53a26a0d71663b48f541fcf796637401a9886eb66bee6b73fe6d60",
    ),
    (
        "license.txt",
        "d8d2562a7cb68ffdfe91fc66af1ed4a8a4e272aa4ab59bea7451ba34b9aba3d4",
    ),
    (
        "ofl-notosansarabic.txt",
        "a7a5a25eb188bf1cd96982030d53e23c33485c69b1044a562254226857ee13af",
    ),
    (
        "ofl-notosansarabic.txt",
        "fa27a4641d00020ca4522b71d7e9d2eddafcd5031a2e55b4cfb3eedfe33a865a",
    ),
    (
        "ofl-alexandria.txt",
        "56372aed19c2701f50e6e784110af55bf8796ed51648805324ad1adb0a3860bb",
    ),
    (
        "ofl-alexandria.txt",
        "f26bcd4d98e9f5b035f52df3760c9fa3daa1ae7d253f1453c7435e9f8241c2ed",
    ),
    (
        "third-party-notices.txt",
        "151d68b61cfda3d9c614c6830d68f79ff62726b10747811bbd7fe27f9d57de90",
    ),
    (
        "third-party-notices.txt",
        "206d8d27c4dc061000154bc8a05644a1b1295bda22971c0dec8406c84daecdcc",
    ),
    (
        "third-party-notices.txt",
        "2ac315a657d876c040bc597383d534cf0515c099ff21267aa5a7a802086a2882",
    ),
    (
        "third-party-notices.txt",
        "37de9a099f0467a1824a494444d4db0ba05aaceb67abed056227caff4753a499",
    ),
    (
        "third-party-notices.txt",
        "6ad83b270f4584f2f9fb0d73c5411d8d3b1ccc29af72d8262b44ccec70878a54",
    ),
    (
        "third-party-notices.txt",
        "4118e83e94fb359a5f29d9e19596c5863c1477f2ecbac9e954ee502f767f248b",
    ),
    (
        "third-party-notices.txt",
        "4d23c7cd18865d6b3dee0406ea9f54ff9ed9a5f7dd517a631fd63bdd8b0f1a28",
    ),
    (
        "third-party-notices.txt",
        "526ed94855c7e9bf05842988d21b1e33adee5f4c529e58b105a06f9fda33435e",
    ),
    (
        "third-party-notices.txt",
        "544388346d202b25e8284718c64dd52756c82358527c13daf86a6d1c51af04fa",
    ),
    (
        "third-party-notices.txt",
        "5ec335bbfa9e7f00fcd247a5057bb3b1eeb87831548e7cd506dbd70da0912ce2",
    ),
    (
        "third-party-notices.txt",
        "67df6e79c0249c6e6641befcf60bf466edaec9c2249add529be8d2da5672a5c1",
    ),
    (
        "third-party-notices.txt",
        "6b284a71e207a5218d855a3f82cb1c669176e18e66fa5626008274fb4359c718",
    ),
    (
        "third-party-notices.txt",
        "72a92818d23d8cbff1713f5ee37676a0be31adf18d2baf2055a03823d0fd08f5",
    ),
    (
        "third-party-notices.txt",
        "7db71e5a32bf49f4f6a87d060d0f23a18f3d6b7fdc88830e25773e62531fbd62",
    ),
    (
        "third-party-notices.txt",
        "807e8b573be8bcea2b2b94a82da764d2acb1aecd88e8137b423214d7ba1350dd",
    ),
    (
        "third-party-notices.txt",
        "834bed62e75551430b7ce90c5438b74e0b22d984c41cc30977a621eb6c1e13ee",
    ),
    (
        "third-party-notices.txt",
        "8bd8343f8643d7cfb3614477276b4091f3e69af939eec3874750bc789b5a0367",
    ),
    (
        "third-party-notices.txt",
        "949fdc0d83de81c731819685213b3559c07977a6edb77a877c97cdc9cf819454",
    ),
    (
        "third-party-notices.txt",
        "9c38c38682cd8d9a6f103f2e96b88132094c9cfa51bacc125b7cc26c05aab09f",
    ),
    (
        "third-party-notices.txt",
        "ba18c76f76f5a93d2c347d8fa779647de81ef486a7a6677ea67ae088f9c055fc",
    ),
    (
        "third-party-notices.txt",
        "eebe200615267d74aae58e6f4f82687417383127ff5fd218b2b655a460eb73d3",
    ),
    (
        "third-party-notices.txt",
        "f193e8e3a48733ba1bd9e0e026a27b3fa62f4c172dc2ab61eff70a992d2186ad",
    ),
    (
        "third-party-notices.txt",
        "f985fe1c1b53d8119ff4ff44e51065fd5136497fc0557d165ddab10c02181fbf",
    ),
];

impl AppUninstallConfig {
    /// Standard Bareed uninstall configuration matching Bareed's `packaging/uninstall.rs`.
    pub fn bareed(version: impl Into<String>) -> Self {
        Self {
            paths: AppPaths::bareed(),
            version: version.into(),
            publisher: "Hamza Labs".into(),
            url: "https://bareed.hamzalabs.dev/".into(),
            registry_key: "Bareed".into(),
            uninstaller_name: "BareedUninstall.exe".into(),
            worker_prefix: "BareedUninstall-".into(),
            app_container: Some("hamzalabs.bareed.attachmentviewer".into()),
            allowed_profile_names: vec![
                "vault".into(),
                "vault.lock".into(),
                "mail.rocks".into(),
                "updates".into(),
                "theme.txt".into(),
                "Print".into(),
                "Opened attachments".into(),
            ],
            allowed_profile_tmp_prefix: Some(".bareed-vault-tmp-".into()),
            extra_program_entries: vec!["providers".into()],
            known_app_files: vec![
                "Bareed.exe".into(),
                ".maktab-manifest".into(),
                "logo.png".into(),
                "logo-small.svg".into(),
            ],
            legacy_doc_hashes: BAREED_RELEASED_DOC_HASHES
                .iter()
                .chain(BAREED_RELEASED_PROGRAM_HASHES)
                .map(|(rel, hex)| ((*rel).to_owned(), (*hex).to_owned()))
                .collect(),
        }
    }

    /// Registry values for Settings > Apps / Programs and Features.
    pub fn entry(&self, dir: &Path, size_kib: u32) -> Vec<(&'static str, Value)> {
        use Value::*;
        let install_location = match self.paths.layout {
            super::install_paths::InstallLayout::Versioned => dir.parent().unwrap_or(dir),
            super::install_paths::InstallLayout::Flat => dir,
        };
        let uninstaller = windows_path(&dir.join(&self.uninstaller_name));
        vec![
            ("DisplayName", Text(self.paths.app_name.clone())),
            ("DisplayVersion", Text(self.version.clone())),
            ("Publisher", Text(self.publisher.clone())),
            (
                "DisplayIcon",
                Text(format!(
                    "{},0",
                    windows_path(&dir.join(format!("{}.exe", self.paths.app_name)))
                )),
            ),
            ("InstallLocation", Text(windows_path(install_location))),
            ("EstimatedSize", Number(size_kib)),
            ("UninstallString", Text(format!("\"{uninstaller}\""))),
            (
                "QuietUninstallString",
                Text(format!("\"{uninstaller}\" --quiet")),
            ),
            ("URLInfoAbout", Text(self.url.clone())),
            ("NoModify", Number(1)),
            ("NoRepair", Number(1)),
        ]
    }
}

fn dir_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path).map_or(0, |entries| {
        entries.flatten().map(|e| dir_bytes(&e.path())).sum()
    })
}

/// Computes `dir`'s size in KiB for `EstimatedSize`.
pub fn size_kib(dir: &Path) -> u32 {
    dir_bytes(dir).div_ceil(1024).min(u32::MAX as u64) as u32
}

/// What setup and the uninstaller may modify outside the install folder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scope {
    /// Parent of the Uninstall entry under HKCU.
    pub registry: Option<String>,
    /// Whether to delete Windows AppContainer profiles.
    pub container: bool,
    /// Desktop folder for cleaning up a matching shortcut.
    pub desktop: Option<PathBuf>,
    /// The user's own folders, where the running uninstaller may wait when
    /// the install is a link to another drive.
    pub own: Vec<PathBuf>,
}

impl Scope {
    /// Isolated scope touching neither HKCU, AppContainers, nor the desktop.
    pub fn isolated() -> Self {
        Self {
            registry: None,
            container: false,
            desktop: None,
            own: Vec::new(),
        }
    }

    /// The key whose commands Windows runs once as this user next signs in:
    /// RunOnce, beside the Uninstall key.
    pub fn run_once(&self) -> Option<String> {
        let (parent, _) = self.registry.as_ref()?.rsplit_once('\\')?;
        Some(format!(r"{parent}\RunOnce"))
    }

    /// Live Windows scope, redirecting to a throwaway HKCU root when
    /// `BAREED_TEST_REGISTRY_ROOT` or `MAKTAB_SETUP_TEST_REGISTRY_ROOT` is set.
    #[cfg(windows)]
    pub fn system() -> Self {
        use windows_sys::Win32::UI::Shell::{
            FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_LocalAppData,
            FOLDERID_Profile, FOLDERID_RoamingAppData,
        };
        #[cfg(any(test, feature = "test-registry"))]
        if let Some(root) = env::var(BAREED_TEST_ROOT)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                env::var(MAKTAB_TEST_ROOT)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })
        {
            return Self {
                registry: test_parent(&root),
                ..Self::isolated()
            };
        }
        let own = [
            &FOLDERID_LocalAppData,
            &FOLDERID_RoamingAppData,
            &FOLDERID_Profile,
            &FOLDERID_Documents,
            &FOLDERID_Downloads,
        ];
        Self {
            registry: Some(UNINSTALL_KEY.into()),
            container: true,
            desktop: known_folder(&FOLDERID_Desktop),
            own: own.into_iter().filter_map(known_folder).collect(),
        }
    }
}

/// Validates a throwaway HKCU test root (`Software\BareedTest-<alnum/dash>` or
/// `Software\MaktabTest-<alnum/dash>`), refusing anything else so real keys
/// can never be targeted by accident.
pub fn test_parent(root: &str) -> Option<String> {
    let root = root
        .strip_prefix(r"HKCU\")
        .unwrap_or(root)
        .trim_end_matches('\\');
    let name = root
        .strip_prefix(r"Software\BareedTest-")
        .or_else(|| root.strip_prefix(r"Software\MaktabTest-"))?;
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        .then(|| format!(r"{root}\Uninstall"))
}

#[cfg(windows)]
pub fn known_folder(folder: &windows_sys::core::GUID) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::{System::Com::CoTaskMemFree, UI::Shell::SHGetKnownFolderPath};
    // SAFETY: `SHGetKnownFolderPath` allocates a NUL-terminated UTF-16 buffer
    // via COM task allocator on success; freed via `CoTaskMemFree`.
    unsafe {
        let mut path = std::ptr::null_mut();
        let found = SHGetKnownFolderPath(folder, 0, std::ptr::null_mut(), &mut path) >= 0
            && !path.is_null();
        let result = found.then(|| {
            let len = (0..).take_while(|&i| *path.add(i) != 0).count();
            PathBuf::from(std::ffi::OsString::from_wide(std::slice::from_raw_parts(
                path, len,
            )))
        });
        if !path.is_null() {
            CoTaskMemFree(path.cast());
        }
        result
    }
}

/// Lists the app in Windows Settings > Apps under `scope.registry`.
#[cfg(any(windows, test))]
pub fn register(cfg: &AppUninstallConfig, dir: &Path, scope: &Scope) -> io::Result<()> {
    if let Some(parent) = &scope.registry {
        registry::write(parent, &cfg.registry_key, &cfg.entry(dir, size_kib(dir)))?;
    }
    Ok(())
}

/// Accepts local absolute paths only so shortcut/registry verification can
/// never trigger a network lookup, traverse a `..` escape, or accept a
/// trailing dot/space alias.
fn local_path(path: &Path, directory: bool) -> bool {
    use std::path::Component;
    let raw = path.as_os_str().to_string_lossy();
    if raw.is_empty() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        let mut parts = path.components();
        matches!(
            parts.next(),
            Some(Component::Prefix(p))
                if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        ) && parts.next() == Some(Component::RootDir)
            && parts.all(|c| {
                matches!(
                    c,
                    Component::Normal(n)
                        if n.to_str().is_some_and(|s| {
                            !s.ends_with(['.', ' ']) && !s.contains([':', '"', '\0'])
                        })
                )
            })
            && (directory || !raw.ends_with(['/', '\\']))
    }
    #[cfg(not(windows))]
    {
        let mut parts = path.components();
        parts.next() == Some(Component::RootDir)
            && parts.all(|c| {
                matches!(
                    c,
                    Component::Normal(n)
                        if n.to_str().is_some_and(|s| {
                            !s.ends_with(['.', ' ']) && !s.contains(['"', '\0'])
                        })
                )
            })
            && (directory || !raw.ends_with('/'))
    }
}

/// Converts a path string stored in registry/MS-SHLLINK into a host `PathBuf`
/// without trimming whitespace or silently stripping invalid characters.
fn parse_stored_path(raw: &str) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(raw)
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(raw.replace('\\', "/"))
    }
}

#[cfg(windows)]
type FileIdentity = (u64, [u8; 16]);

#[cfg(unix)]
type FileIdentity = (u64, u64);

#[cfg(windows)]
pub(super) fn file_id(file: &fs::File) -> io::Result<FileIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
    };
    // SAFETY: `FILE_ID_INFO` is a plain C data struct where all-zeros is valid.
    let mut info: FILE_ID_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: `file.as_raw_handle()` stays valid for the duration of the call
    // and `info` has exact byte size `size_of::<FILE_ID_INFO>()`.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

#[cfg(unix)]
pub(super) fn file_id(file: &fs::File) -> io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn open_dir_no_follow(path: &Path) -> io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };
    fs::File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[cfg(unix)]
fn open_dir_no_follow(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(windows)]
fn open_leaf_no_follow(path: &Path) -> io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };
    fs::File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[cfg(unix)]
fn open_leaf_no_follow(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

/// Holds the original staging directory open so a replacement at the same
/// path cannot inherit the setup run's ownership, even after a rename.
pub struct CreatedDirectory(fs::File);

impl CreatedDirectory {
    pub fn observe(path: &Path) -> io::Result<Self> {
        let file = open_dir_no_follow(path)?;
        let meta = file.metadata()?;
        if !meta.is_dir() || super::owned_tree::is_symlink_or_reparse(&meta) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self(file))
    }

    pub fn still_at(&self, path: &Path) -> bool {
        matches!((file_id(&self.0), open_dir_identity(path)), (Ok(a), Ok((b, false))) if a == b)
    }
}

/// Opens a directory without following a reparse point at the leaf and returns
/// `(file_id, is_reparse)` if it is a directory (or directory reparse point).
fn open_dir_identity(path: &Path) -> io::Result<(FileIdentity, bool)> {
    let f = open_dir_no_follow(path)?;
    let meta = f.metadata()?;
    let is_reparse = super::owned_tree::is_symlink_or_reparse(&meta);
    if !meta.is_dir() && !is_reparse {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected directory",
        ));
    }
    Ok((file_id(&f)?, is_reparse))
}

/// Compares two filesystem paths by OS volume serial and file ID (NTFS
/// `FileIdInfo` on Windows; `(dev, ino)` on Unix) so 8.3 short paths such as
/// `C:\Users\RUNNER~1\...` match their long equivalents without string-guessing.
///
/// - When both targets exist: compares their non-followed OS identities (and
///   for files, requires both to be plain regular files in the same verified
///   parent directory). A foreign junction/symlink pointing to our real folder
///   never matches (`is_reparse` mismatch).
/// - When both targets are missing (`NotFound`): requires both immediate
///   parents to exist with matching OS directory identity AND an exact matching
///   leaf file name (case-insensitive on Windows, exact on Unix; never trimmed).
/// - Anything unresolved, relative, malformed, or mismatched returns `false`.
pub fn same_path(actual: &Path, wanted: &Path, directory: bool) -> bool {
    if !local_path(actual, directory) || !local_path(wanted, directory) {
        return false;
    }
    let compare = || -> io::Result<bool> {
        if directory {
            return match (open_dir_identity(actual), open_dir_identity(wanted)) {
                (Ok((lid, lrep)), Ok((rid, rrep))) => Ok(lrep == rrep && lid == rid),
                (Err(l), Err(r))
                    if l.kind() == io::ErrorKind::NotFound
                        && r.kind() == io::ErrorKind::NotFound =>
                {
                    let (Some(lp), Some(rp)) = (actual.parent(), wanted.parent()) else {
                        return Ok(false);
                    };
                    let (Some(ln), Some(rn)) = (
                        actual.file_name().and_then(|n| n.to_str()),
                        wanted.file_name().and_then(|n| n.to_str()),
                    ) else {
                        return Ok(false);
                    };
                    let (lid, lrep) = open_dir_identity(lp)?;
                    let (rid, rrep) = open_dir_identity(rp)?;
                    Ok(lrep == rrep && lid == rid && entry_name_eq(ln, rn, cfg!(windows)))
                }
                _ => Ok(false),
            };
        }
        let (Some(lp), Some(rp)) = (actual.parent(), wanted.parent()) else {
            return Ok(false);
        };
        let (lpid, lprep) = open_dir_identity(lp)?;
        let (rpid, rprep) = open_dir_identity(rp)?;
        if lprep != rprep || lpid != rpid {
            return Ok(false);
        }
        match (open_leaf_no_follow(actual), open_leaf_no_follow(wanted)) {
            (Ok(left), Ok(right)) => {
                for f in [&left, &right] {
                    let meta = f.metadata()?;
                    if !meta.is_file() || super::owned_tree::is_symlink_or_reparse(&meta) {
                        return Ok(false);
                    }
                }
                Ok(file_id(&left)? == file_id(&right)?)
            }
            (Err(l), Err(r))
                if l.kind() == io::ErrorKind::NotFound && r.kind() == io::ErrorKind::NotFound =>
            {
                let (Some(ln), Some(rn)) = (
                    actual.file_name().and_then(|n| n.to_str()),
                    wanted.file_name().and_then(|n| n.to_str()),
                ) else {
                    return Ok(false);
                };
                Ok(entry_name_eq(ln, rn, cfg!(windows)))
            }
            _ => Ok(false),
        }
    };
    compare().unwrap_or(false)
}

/// Snapshot of the four ownership-defining Uninstall registry values captured
/// while the install directory and uninstaller executable still exist on disk,
/// so final deletion can verify the key was not swapped after removal began.
#[cfg(any(windows, test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryOwnershipSnapshot {
    pub values: [Option<Value>; 4],
}

#[cfg(any(windows, test))]
pub fn read_registry_snapshot(parent: &str, key: &str) -> RegistryOwnershipSnapshot {
    RegistryOwnershipSnapshot {
        values: [
            registry::read(parent, key, "Publisher"),
            registry::read(parent, key, "InstallLocation"),
            registry::read(parent, key, "UninstallString"),
            registry::read(parent, key, "QuietUninstallString"),
        ],
    }
}

/// Verifies ownership of `HKCU\<parent>\<key>` while `dir` and
/// `uninstaller_name` exist on disk and returns the exact value snapshot to
/// re-check immediately before deleting the key.
#[cfg(any(windows, test))]
pub fn capture_owned_registry_snapshot(
    parent: &str,
    key: &str,
    expected_publisher: &str,
    layout: InstallLayout,
    dir: &Path,
    uninstaller_name: &str,
) -> Option<RegistryOwnershipSnapshot> {
    let snap = read_registry_snapshot(parent, key);
    if registry_snapshot_owned(&snap, expected_publisher, layout, dir, uninstaller_name) {
        Some(snap)
    } else {
        None
    }
}

#[cfg(any(windows, test))]
fn registry_snapshot_owned(
    snap: &RegistryOwnershipSnapshot,
    expected_publisher: &str,
    layout: InstallLayout,
    dir: &Path,
    uninstaller_name: &str,
) -> bool {
    let [
        Some(Value::Text(publisher)),
        Some(Value::Text(location)),
        Some(Value::Text(normal)),
        Some(Value::Text(quiet)),
    ] = &snap.values
    else {
        return false;
    };
    let install_location = match layout {
        InstallLayout::Versioned => dir.parent().unwrap_or(dir),
        InstallLayout::Flat => dir,
    };
    if publisher != expected_publisher
        || !same_path(&parse_stored_path(location), install_location, true)
    {
        return false;
    }
    // Both released writers quote the executable, including paths without spaces.
    // Only the quiet command has an argument. Resolve aliases while the files exist.
    let matches = |expected: &Path| {
        [(normal, "\""), (quiet, "\" --quiet")]
            .into_iter()
            .all(|(cmd, suffix)| {
                cmd.strip_prefix('"')
                    .and_then(|rest| rest.strip_suffix(suffix))
                    .is_some_and(|path| {
                        !path.contains('"') && same_path(&parse_stored_path(path), expected, false)
                    })
            })
    };
    matches(&dir.join(uninstaller_name))
        || (layout == InstallLayout::Flat
            && dir
                .parent()
                .zip(dir.file_name().and_then(|n| n.to_str()))
                .is_some_and(|(base, app)| {
                    matches(&base.join(format!(".{app}-uninstall-recovery.exe")))
                }))
}

/// Requires the publisher, location and both commands written by setup.
#[cfg(any(windows, test))]
pub fn registry_entry_owned_with_uninstaller(
    parent: &str,
    key: &str,
    expected_publisher: &str,
    layout: InstallLayout,
    dir: &Path,
    uninstaller_name: &str,
) -> bool {
    capture_owned_registry_snapshot(
        parent,
        key,
        expected_publisher,
        layout,
        dir,
        uninstaller_name,
    )
    .is_some()
}

#[cfg(any(windows, test))]
pub fn registry_entry_owned(
    parent: &str,
    key: &str,
    expected_publisher: &str,
    layout: InstallLayout,
    dir: &Path,
) -> bool {
    let default_uninstaller = match layout {
        InstallLayout::Flat => "uninstall.exe".to_owned(),
        InstallLayout::Versioned => {
            let app_name = dir
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or(key);
            format!("{app_name}Uninstall.exe")
        }
    };
    registry_entry_owned_with_uninstaller(
        parent,
        key,
        expected_publisher,
        layout,
        dir,
        &default_uninstaller,
    )
}

/// Expected filesystem kind of a managed sibling entry in `base`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProgramEntryKind {
    StateFile,
    ManagedDir,
    StageDir,
    ExtraDir,
}

fn entry_name_eq(a: &str, b: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn strip_entry_prefix<'a>(name: &'a str, prefix: &str, case_insensitive: bool) -> Option<&'a str> {
    if !case_insensitive {
        return name.strip_prefix(prefix);
    }
    if name.len() >= prefix.len()
        && name.is_char_boundary(prefix.len())
        && name[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&name[prefix.len()..])
    } else {
        None
    }
}

fn classify_program_entry_for(
    cfg: &AppUninstallConfig,
    base: &Path,
    name: &str,
    case_insensitive: bool,
) -> Option<ProgramEntryKind> {
    let stem = &cfg.paths.stem;
    let state_files = [
        format!(".{stem}-quit"),
        format!(".{stem}-update-failed"),
        format!(".{stem}-recover"),
    ];
    if state_files
        .iter()
        .any(|f| entry_name_eq(f, name, case_insensitive))
    {
        return Some(ProgramEntryKind::StateFile);
    }
    match cfg.paths.layout {
        InstallLayout::Versioned => {
            let versioned_dirs = [
                "current".to_owned(),
                format!(".{stem}-previous"),
                format!(".{stem}-unfinished-uninstall"),
            ];
            let stage_prefix = format!(".{stem}-stage-");
            if strip_entry_prefix(name, &stage_prefix, case_insensitive).is_some_and(|suffix| {
                suffix.len() == 6 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
            }) {
                Some(ProgramEntryKind::StageDir)
            } else if strip_entry_prefix(name, &format!(".{stem}-rollback-"), case_insensitive)
                .is_some_and(|suffix| {
                    suffix.len() == 6 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
                })
                || versioned_dirs
                    .iter()
                    .any(|f| entry_name_eq(f, name, case_insensitive))
            {
                Some(ProgramEntryKind::ManagedDir)
            } else if cfg
                .extra_program_entries
                .iter()
                .any(|e| entry_name_eq(e, name, case_insensitive))
            {
                Some(ProgramEntryKind::ExtraDir)
            } else {
                None
            }
        }
        InstallLayout::Flat => {
            let old_prefix = cfg.paths.scratch_prefix("old");
            let new_prefix = cfg.paths.scratch_prefix("new");
            let stage_prefix = cfg.paths.scratch_prefix("stage");
            let removing_name = cfg
                .paths
                .removing_dir(&base.join(&cfg.paths.app_name))
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let is_flat_scratch = |prefix: &str| {
                strip_entry_prefix(name, prefix, case_insensitive).is_some_and(|suffix| {
                    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
                })
            };
            if is_flat_scratch(&stage_prefix) {
                Some(ProgramEntryKind::StageDir)
            } else if entry_name_eq(name, &cfg.paths.app_name, case_insensitive)
                || entry_name_eq(name, &removing_name, case_insensitive)
                || is_flat_scratch(&old_prefix)
                || is_flat_scratch(&new_prefix)
            {
                Some(ProgramEntryKind::ManagedDir)
            } else {
                None
            }
        }
    }
}

fn classify_program_entry(
    cfg: &AppUninstallConfig,
    base: &Path,
    name: &str,
) -> Option<ProgramEntryKind> {
    classify_program_entry_for(cfg, base, name, cfg!(windows))
}

/// Program entries in the install parent `base` that setup created (excluding
/// permanent lock files `.{stem}-install.lock` / `.<App>-setup.lock`), matched
/// by BOTH exact name AND expected kind (plain file for state files; real plain
/// directory for managed/stage/extra directories — never selecting a plain file
/// named `providers` or a symlink/junction), also returning any listing errors.
pub fn program_files_checked(
    cfg: &AppUninstallConfig,
    base: &Path,
) -> (Vec<PathBuf>, Vec<(PathBuf, io::Error)>) {
    let entries = match fs::read_dir(base) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return (Vec::new(), Vec::new()),
        Err(e) => return (Vec::new(), vec![(base.to_path_buf(), e)]),
    };
    let mut found = Vec::new();
    let mut errors = Vec::new();
    for entry_res in entries {
        let entry = match entry_res {
            Ok(e) => e,
            Err(e) => {
                errors.push((base.to_path_buf(), e));
                continue;
            }
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(kind) = classify_program_entry(cfg, base, &name) else {
            continue;
        };
        let path = entry.path();
        let kind_matches = match kind {
            ProgramEntryKind::StateFile => plain(&path, false),
            ProgramEntryKind::ManagedDir
            | ProgramEntryKind::StageDir
            | ProgramEntryKind::ExtraDir => plain(&path, true),
        };
        if kind_matches {
            found.push(path);
        }
    }
    found.sort();
    (found, errors)
}

/// Program entries in the install parent `base` that setup created (excluding
/// permanent lock files `.{stem}-install.lock` / `.<App>-setup.lock`).
pub fn program_files(cfg: &AppUninstallConfig, base: &Path) -> Vec<PathBuf> {
    program_files_checked(cfg, base).0
}

/// Bareed and Kit used different record names for the same Windows partial.
/// Random and versioned downloads without a record are never cleanup candidates.
fn recorded_update(app: &str, updates: &Path) -> Option<(PathBuf, [u8; 32])> {
    use std::io::Read;
    #[derive(serde::Deserialize)]
    struct Record {
        version: String,
        sha256: String,
        #[serde(rename = "used")]
        _used: u64,
    }
    if app.is_empty() || app.contains(['/', '\\', ':']) || !plain(updates, true) {
        return None;
    }
    let path = updates.join(format!("{app}Setup-partial.exe"));
    if !plain(&path, false) {
        return None;
    }
    let mut expected = None;
    for name in [
        format!("{app}-partial.json"),
        format!("{app}Setup-partial.json"),
    ] {
        let record = updates.join(name);
        if matches!(fs::symlink_metadata(&record), Err(e) if e.kind() == io::ErrorKind::NotFound) {
            continue;
        }
        if !plain(&record, false) {
            return None;
        }
        let mut bytes = Vec::new();
        fs::File::open(&record)
            .ok()?
            .take(4097)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > 4096 {
            return None;
        }
        let saved: Record = serde_json::from_slice(&bytes).ok()?;
        semver::Version::parse(&saved.version).ok()?;
        let digest = super::owned_tree::decode_sha256_hex(&saved.sha256)?;
        if expected.is_some_and(|old| old != digest) {
            return None;
        }
        expected = Some(digest);
    }
    Some((path, expected?))
}

/// Select only the recorded bytes, even if another file has the same signer.
pub fn staged_updates_with_verifier(
    app_name: &str,
    updates: &Path,
    is_signed_ours: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let Ok(_pins) = fs_ops::pin_parents(updates) else {
        return Vec::new();
    };
    recorded_update(app_name, updates)
        .filter(|(p, expected)| {
            super::owned_tree::sha256_regular_file(p).ok() == Some(*expected) && is_signed_ours(p)
        })
        .map(|(p, _)| p)
        .into_iter()
        .collect()
}

pub fn staged_updates(app_name: &str, updates: &Path) -> Vec<PathBuf> {
    staged_updates_with_verifier(app_name, updates, |path| {
        super::install_paths::verify_signed_by_publisher(
            path,
            super::install_paths::OFFICIAL_SIGNING_PUBLISHER,
        )
    })
}

/// Complete uninstall execution plan (parameterized so tests target throwaway
/// folders and keys).
pub struct Plan {
    pub config: AppUninstallConfig,
    pub dir: PathBuf,
    pub scope: Scope,
    pub start_menu: Option<PathBuf>,
    pub profile: PathBuf,
    pub packages: Option<PathBuf>,
    pub worker: PathBuf,
    pub delete_data: bool,
    pub say: Say,
}

/// Summary of items kept or left behind after a completed uninstall.
#[derive(Debug, Default)]
pub struct Done {
    /// Non-fatal leftover items (e.g. a locked shortcut).
    pub problems: Vec<String>,
    /// Data paths kept because a symlink led to them and they may hold other files.
    pub kept: Vec<PathBuf>,
    /// Running uninstaller image parked outside the app folder for [`leave`].
    pub parked: Option<PathBuf>,
    /// The uninstaller that started this one, from [`run_with_gate`]. Finish
    /// it when the last window is closed; dropping it does the same.
    #[cfg(windows)]
    pub launcher: Option<Launcher>,
}

/// The process the user or Windows started, which waits for this one. Its
/// file can only be deleted once it has ended.
#[cfg(windows)]
#[derive(Debug)]
pub struct Launcher {
    pid: u32,
    parked: Option<LauncherFile>,
    recovery: Option<LauncherFile>,
    worker: PathBuf,
}

#[cfg(windows)]
#[derive(Debug)]
struct LauncherFile {
    path: PathBuf,
    /// The object seen and the digest it must have. Without both it stays.
    ours: Option<(fs::File, [u8; 32])>,
}

#[cfg(windows)]
impl Launcher {
    fn observe(plan: &Plan, done: &mut Done, expected: Option<[u8; 32]>) -> Option<Self> {
        worker_dir(&plan.config.worker_prefix)?;
        let pid = env::var("MAKTAB_UNINSTALL_PARENT").ok()?.parse().ok()?;
        let digest = env::current_exe()
            .ok()
            .and_then(|me| super::owned_tree::sha256_regular_file(&me).ok());
        let recovery = plan.config.paths.recovery_uninstaller(&plan.dir);
        let launcher = Self {
            pid,
            parked: done.parked.take().map(|path| {
                let ours = observe_image(&path).zip(expected.filter(|_| digest == expected));
                LauncherFile { path, ours }
            }),
            recovery: fs::symlink_metadata(&recovery).is_ok().then(|| {
                let ours = observe_image(&recovery).zip(digest);
                LauncherFile {
                    path: recovery,
                    ours,
                }
            }),
            worker: plan.worker.clone(),
        };
        (launcher.parked.is_some() || launcher.recovery.is_some()).then_some(launcher)
    }

    /// Let it end, then delete its file. Returns the parked file and the
    /// recovery copy if they are still there.
    pub fn finish(&mut self) -> (Option<PathBuf>, Option<PathBuf>) {
        let (parked, recovery) = (self.parked.take(), self.recovery.take());
        let mut files = parked.iter().chain(&recovery);
        if files.any(|file| file.ours.is_some()) {
            release_launcher(self.pid);
        }
        let left = |file: LauncherFile| {
            let gone = file.ours.is_some_and(|(original, digest)| {
                fs_ops::remove_observed(&file.path, digest, &original).is_ok()
            });
            (!gone).then_some(file.path)
        };
        let folder = parked.as_ref().map(|file| file.path.clone());
        let parked = parked.and_then(left);
        if let (None, Some(path)) = (&parked, folder) {
            unpark(&path, &self.worker);
        }
        (parked, recovery.and_then(left))
    }
}

#[cfg(windows)]
impl Drop for Launcher {
    fn drop(&mut self) {
        self.finish();
    }
}

impl Plan {
    /// Builds a live Windows [`Plan`] for `config` and `dir`.
    #[cfg(windows)]
    pub fn system(
        config: AppUninstallConfig,
        dir: &Path,
        profile_subpath: &str,
    ) -> io::Result<Self> {
        let valid_subpath = !profile_subpath.is_empty()
            && !profile_subpath.starts_with(['\\', '/'])
            && !profile_subpath.ends_with(['\\', '/'])
            && !profile_subpath.contains(':')
            && profile_subpath
                .split(['\\', '/'])
                .all(|seg| !seg.is_empty() && seg != "." && seg != "..");
        if !valid_subpath {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid app profile subpath",
            ));
        }
        let local = AppPaths::base("LOCALAPPDATA")?;
        let profile = local.join(profile_subpath);
        let worker = worker_dir(&config.worker_prefix).unwrap_or_else(env::temp_dir);
        let scope = Scope::system();
        let start_menu = if scope.registry.as_deref() == Some(UNINSTALL_KEY) {
            known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_Programs)
        } else {
            AppPaths::base("APPDATA")
                .ok()
                .map(|p| p.join(r"Microsoft\Windows\Start Menu\Programs"))
        };
        Ok(Self {
            config,
            dir: dir.to_owned(),
            scope,
            start_menu,
            profile,
            packages: Some(local.join("Packages")),
            worker,
            delete_data: false,
            say: english,
        })
    }

    /// Shortcuts (Start menu and Desktop) verified to point to this installation's
    /// executable via [`shortcut_opens`] (never touching another app's `.lnk` or
    /// any symlinked `.lnk`).
    pub fn shortcuts(&self) -> Vec<PathBuf> {
        let link_name = format!("{}.lnk", self.config.paths.app_name);
        let exe = self.config.paths.executable(&self.dir);
        let mut links = Vec::new();
        for folder in self.start_menu.iter().chain(self.scope.desktop.iter()) {
            let link = folder.join(&link_name);
            if shortcut_opens(&link, &exe) {
                links.push(link);
            }
        }
        links
    }

    /// Formats an `io::Error` without Rust's English `(os error N)` suffix.
    pub fn reason(&self, e: &io::Error) -> String {
        match e.raw_os_error() {
            Some(32 | 33) => (self.say)("another program is using it", ""),
            Some(5) => (self.say)("access was denied", ""),
            Some(_) => {
                let text = e.to_string();
                (self.say)(
                    text.split(" (os error ").next().unwrap_or_default().trim(),
                    "",
                )
            }
            None if e.kind() == io::ErrorKind::PermissionDenied => {
                (self.say)("access was denied", "")
            }
            None => {
                const GENERAL: &str = "Windows could not finish this step.";
                let text = e.to_string();
                let said = (self.say)(&text, "");
                if said == text && (self.say)(GENERAL, "") != GENERAL {
                    (self.say)(GENERAL, "")
                } else {
                    said
                }
            }
        }
    }

    fn item(&self, path: &Path, e: &io::Error) -> String {
        format!("{} ({})", shown(path), self.reason(e))
    }

    /// Explains any uninstall error in the window's language, keeping
    /// [`CANCELLED`] verbatim.
    pub fn explain_str(&self, err: &str) -> String {
        if err == CANCELLED {
            CANCELLED.into()
        } else {
            (self.say)(err, "")
        }
    }

    fn unfinished(&self, left: &[String]) -> String {
        (self.say)("Some files could not be removed: {0}", &left.join("; "))
    }
}

const LNK_CLSID: [u8; 16] = [
    0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

fn read_lnk_c_ansi(buf: &[u8], offset: usize) -> Option<String> {
    if offset == 0 || offset >= buf.len() {
        return None;
    }
    let slice = &buf[offset..];
    let end = slice.iter().position(|&b| b == 0)?;
    Some(slice[..end].iter().map(|&b| b as char).collect())
}

fn read_lnk_c_utf16(buf: &[u8], offset: usize) -> Option<String> {
    if offset == 0 || offset >= buf.len() {
        return None;
    }
    let mut units = Vec::new();
    let mut pos = offset;
    while pos + 1 < buf.len() {
        let u = u16::from_le_bytes([buf[pos], buf[pos + 1]]);
        if u == 0 {
            return String::from_utf16(&units).ok();
        }
        units.push(u);
        pos += 2;
    }
    None
}

fn read_lnk_string_data(bytes: &[u8], pos: &mut usize, is_unicode: bool) -> Option<String> {
    if pos.checked_add(2)? > bytes.len() {
        return None;
    }
    let count = u16::from_le_bytes([bytes[*pos], bytes[*pos + 1]]) as usize;
    *pos += 2;
    if is_unicode {
        let byte_len = count.checked_mul(2)?;
        let end = pos.checked_add(byte_len)?;
        if end > bytes.len() {
            return None;
        }
        let units: Vec<u16> = bytes[*pos..end]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        *pos = end;
        String::from_utf16(&units).ok()
    } else {
        let end = pos.checked_add(count)?;
        if end > bytes.len() {
            return None;
        }
        let s: String = bytes[*pos..end].iter().map(|&b| b as char).collect();
        *pos = end;
        Some(s)
    }
}

/// Resolves a MS-SHLLINK `RELATIVE_PATH` string against `link_dir` without
/// trimming whitespace or altering case, collapsing `.`/`..` segments relative
/// to `link_dir` so `same_path` can verify the resolved local path by volume
/// serial and file ID.
fn resolve_lnk_relative(link_dir: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() {
        return None;
    }
    let bytes = rel.as_bytes();
    let is_abs = rel.starts_with(['\\', '/'])
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':');
    let combined = if is_abs {
        rel.to_owned()
    } else {
        format!(
            "{}\\{}",
            windows_path(link_dir).trim_end_matches(['\\', '/']),
            rel
        )
    };
    let unified = combined.replace('/', "\\");
    let mut prefix = String::new();
    let mut rest = unified.as_str();
    let ubytes = rest.as_bytes();
    if ubytes.len() >= 2 && ubytes[0].is_ascii_alphabetic() && ubytes[1] == b':' {
        prefix.push_str(&rest[..2]);
        rest = &rest[2..];
        if let Some(after) = rest.strip_prefix('\\') {
            prefix.push('\\');
            rest = after;
        }
    } else if let Some(after) = rest.strip_prefix('\\') {
        prefix.push('\\');
        rest = after;
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in rest.split('\\') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let joined = format!("{prefix}{}", parts.join("\\"));
    Some(parse_stored_path(&joined))
}

#[cfg(windows)]
fn resolve_lnk_target_com(link: &Path) -> Option<String> {
    use std::{ffi::c_void, os::windows::ffi::OsStrExt, ptr, ptr::NonNull};
    use windows_sys::{
        Win32::System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        core::{GUID, HRESULT},
    };
    const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x00021401_0000_0000_c000_000000000046);
    const IID_SHELL_LINK_W: GUID = GUID::from_u128(0x000214f9_0000_0000_c000_000000000046);
    const IID_PERSIST_FILE: GUID = GUID::from_u128(0x0000010b_0000_0000_c000_000000000046);
    const RPC_E_CHANGED_MODE: HRESULT = 0x8001_0106u32 as i32;
    const SLGP_RAWPATH: u32 = 4;

    type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
    type QueryFn = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
    type LoadFn = unsafe extern "system" fn(*mut c_void, *const u16, u32) -> HRESULT;
    type GetPathFn =
        unsafe extern "system" fn(*mut c_void, *mut u16, i32, *mut c_void, u32) -> HRESULT;

    unsafe fn vtable_fn<T: Copy>(obj: NonNull<c_void>, index: usize) -> T {
        unsafe {
            let table = *(obj.as_ptr() as *const *const usize);
            std::mem::transmute_copy(&*table.add(index))
        }
    }

    let wide_link: Vec<u16> = link.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        let init_hr = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let should_uninit = init_hr >= 0;
        if init_hr < 0 && init_hr != RPC_E_CHANGED_MODE {
            return None;
        }
        let result = (|| -> Option<String> {
            let mut shell: *mut c_void = ptr::null_mut();
            if CoCreateInstance(
                &CLSID_SHELL_LINK,
                ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_SHELL_LINK_W,
                &mut shell,
            ) < 0
            {
                return None;
            }
            let shell = NonNull::new(shell)?;
            let mut persist: *mut c_void = ptr::null_mut();
            let qhr =
                vtable_fn::<QueryFn>(shell, 0)(shell.as_ptr(), &IID_PERSIST_FILE, &mut persist);
            let out = if qhr >= 0
                && let Some(persist) = NonNull::new(persist)
            {
                // IPersistFile::Load = vtable index 5 (STGM_READ = 0).
                let lhr = vtable_fn::<LoadFn>(persist, 5)(persist.as_ptr(), wide_link.as_ptr(), 0);
                let path = if lhr >= 0 {
                    let mut buf = vec![0u16; 4096];
                    // IShellLinkW::GetPath = vtable index 3.
                    let ghr = vtable_fn::<GetPathFn>(shell, 3)(
                        shell.as_ptr(),
                        buf.as_mut_ptr(),
                        buf.len() as i32,
                        ptr::null_mut(),
                        SLGP_RAWPATH,
                    );
                    if ghr >= 0 {
                        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                        (len > 0).then(|| String::from_utf16_lossy(&buf[..len]))
                    } else {
                        None
                    }
                } else {
                    None
                };
                vtable_fn::<ReleaseFn>(persist, 2)(persist.as_ptr());
                path
            } else {
                None
            };
            vtable_fn::<ReleaseFn>(shell, 2)(shell.as_ptr());
            out
        })();
        if should_uninit {
            CoUninitialize();
        }
        result
    }
}

/// Parses `link` strictly as a Windows `.lnk` file and verifies its real target
/// equals `target` by OS volume serial and file ID ([`same_path`]). Returns the
/// SHA-256 digest of the exact verified `.lnk` bytes so deletion can pin and
/// re-verify the shortcut before removing it.
pub fn shortcut_digest_if_opens(link: &Path, target: &Path) -> Option<[u8; 32]> {
    use io::Read;
    use sha2::{Digest, Sha256};
    let _parents = fs_ops::pin_parents(link).ok()?;
    if !plain(link, false) {
        return None;
    }
    let link_dir = link.parent()?;
    let file = fs::File::open(link).ok()?;
    let mut bytes = Vec::new();
    if file.take(64 * 1024 + 1).read_to_end(&mut bytes).is_err() || bytes.len() > 64 * 1024 {
        return None;
    }
    if bytes.len() < 76 || bytes[..4] != [0x4c, 0x00, 0x00, 0x00] || bytes[4..20] != LNK_CLSID {
        return None;
    }

    const HAS_LINK_TARGET_ID_LIST: u32 = 0x0001;
    const HAS_LINK_INFO: u32 = 0x0002;
    const HAS_NAME: u32 = 0x0004;
    const HAS_RELATIVE_PATH: u32 = 0x0008;
    const HAS_WORKING_DIR: u32 = 0x0010;
    const HAS_ARGUMENTS: u32 = 0x0020;
    const HAS_ICON_LOCATION: u32 = 0x0040;
    const IS_UNICODE: u32 = 0x0080;

    let flags = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    let mut pos = 76usize;

    if (flags & HAS_LINK_TARGET_ID_LIST) != 0 {
        if pos + 2 > bytes.len() {
            return None;
        }
        let id_size = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        pos = pos.checked_add(2)?.checked_add(id_size)?;
        if pos > bytes.len() {
            return None;
        }
    }

    let mut link_info_target: Option<PathBuf> = None;
    if (flags & HAS_LINK_INFO) != 0 {
        if pos + 28 > bytes.len() {
            return None;
        }
        let info_size =
            u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                as usize;
        let hdr_size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let info_flags = u32::from_le_bytes([
            bytes[pos + 8],
            bytes[pos + 9],
            bytes[pos + 10],
            bytes[pos + 11],
        ]);
        if info_size < 28 || hdr_size < 28 || hdr_size > info_size || pos + info_size > bytes.len()
        {
            return None;
        }
        let info = &bytes[pos..pos + info_size];
        if (info_flags & 1) != 0 {
            let base_ansi_off =
                u32::from_le_bytes([info[16], info[17], info[18], info[19]]) as usize;
            let suffix_ansi_off =
                u32::from_le_bytes([info[24], info[25], info[26], info[27]]) as usize;
            let unicode_pair = if hdr_size >= 36 {
                let base_uni_off =
                    u32::from_le_bytes([info[28], info[29], info[30], info[31]]) as usize;
                let suffix_uni_off =
                    u32::from_le_bytes([info[32], info[33], info[34], info[35]]) as usize;
                read_lnk_c_utf16(info, base_uni_off).map(|b| {
                    (
                        b,
                        read_lnk_c_utf16(info, suffix_uni_off).unwrap_or_default(),
                    )
                })
            } else {
                None
            };
            let (pair, is_unicode_li) = match unicode_pair {
                Some(p) => (Some(p), true),
                None => (
                    read_lnk_c_ansi(info, base_ansi_off).map(|b| {
                        (
                            b,
                            read_lnk_c_ansi(info, suffix_ansi_off).unwrap_or_default(),
                        )
                    }),
                    false,
                ),
            };
            if let Some((base_str, suffix_str)) = pair {
                let full = if suffix_str.is_empty() {
                    base_str
                } else {
                    format!(
                        "{}\\{}",
                        base_str.trim_end_matches(['\\', '/']),
                        suffix_str.trim_start_matches(['\\', '/'])
                    )
                };
                // Windows writes `?` in ANSI-only LinkInfo (`hdr_size < 36`) for
                // non-ASCII (e.g. Arabic) paths; treat lossy ANSI as absent so
                // Unicode `RELATIVE_PATH` / COM `GetPath` resolves the real target.
                if (is_unicode_li || !full.contains('?')) && !full.is_empty() {
                    link_info_target = Some(parse_stored_path(&full));
                }
            }
        }
        pos += info_size;
    }

    let is_unicode = (flags & IS_UNICODE) != 0;
    if (flags & HAS_NAME) != 0 {
        read_lnk_string_data(&bytes, &mut pos, is_unicode)?;
    }
    let relative_target = if (flags & HAS_RELATIVE_PATH) != 0 {
        let rel = read_lnk_string_data(&bytes, &mut pos, is_unicode)?;
        Some(resolve_lnk_relative(link_dir, &rel)?)
    } else {
        None
    };
    // Every declared MS-SHLLINK StringData field MUST parse cleanly; a
    // truncated WORKING_DIR, ARGUMENTS, or ICON_LOCATION means the shortcut
    // is malformed and therefore not ours.
    if (flags & HAS_WORKING_DIR) != 0 {
        read_lnk_string_data(&bytes, &mut pos, is_unicode)?;
    }
    if (flags & HAS_ARGUMENTS) != 0 {
        read_lnk_string_data(&bytes, &mut pos, is_unicode)?;
    }
    if (flags & HAS_ICON_LOCATION) != 0 {
        read_lnk_string_data(&bytes, &mut pos, is_unicode)?;
    }
    // Validate ExtraData blocks and TerminalBlock if present.
    while pos < bytes.len() {
        if pos + 4 > bytes.len() {
            return None;
        }
        let block_size =
            u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                as usize;
        if block_size < 4 {
            pos += 4;
            break;
        }
        if block_size < 8 || pos.checked_add(block_size).is_none_or(|e| e > bytes.len()) {
            return None;
        }
        pos += block_size;
    }
    if pos != bytes.len() {
        return None;
    }

    let matches_target = |candidate: &Path| same_path(candidate, target, false);

    let matched = match (link_info_target.as_deref(), relative_target.as_deref()) {
        (Some(li), Some(rel)) => matches_target(li) && matches_target(rel),
        (Some(li), None) => matches_target(li),
        (None, Some(rel)) => matches_target(rel),
        (None, None) => {
            #[cfg(windows)]
            {
                resolve_lnk_target_com(link)
                    .map(|p| parse_stored_path(&p))
                    .is_some_and(|p| matches_target(&p))
            }
            #[cfg(not(windows))]
            {
                false
            }
        }
    };
    matched.then(|| Sha256::digest(&bytes).into())
}

/// Returns `true` iff `link` is a plain regular Windows `.lnk` file whose real
/// target (parsed from MS-SHLLINK `LinkInfo` and/or `RELATIVE_PATH` resolved
/// against `link.parent()`, never from `ICON_LOCATION`, `WORKING_DIR`, or raw
/// substring scanning) equals `target` by volume serial and file ID. Unreadable
/// or corrupt shortcuts return `false` (keep).
pub fn shortcut_opens(link: &Path, target: &Path) -> bool {
    shortcut_digest_if_opens(link, target).is_some()
}

/// Parks `link` beside itself, verifies its SHA-256 equals `expected_sha`, and
/// deletes the parked copy; restores `link` intact if it changed since check.
pub fn remove_verified_shortcut(
    link: &Path,
    expected_sha: [u8; 32],
) -> Result<super::owned_tree::VerifiedParkRemove, (PathBuf, io::Error)> {
    let Ok(_parents) = fs_ops::pin_parents(link) else {
        return Ok(super::owned_tree::VerifiedParkRemove::Kept);
    };
    let parent = link.parent().ok_or_else(|| {
        (
            link.to_path_buf(),
            io::Error::new(io::ErrorKind::InvalidInput, "shortcut has no parent"),
        )
    })?;
    super::owned_tree::park_verify_and_finalize(
        link,
        Some(expected_sha),
        |_| true,
        |src| {
            let parked = parent.join(format!(".maktab-lnk-park-{}", random_token()));
            patient(|| fs_ops::rename_verified(src, &parked, expected_sha))?;
            Ok(parked)
        },
        |_| {},
        |parked| {
            patient(|| fs_ops::remove_verified(parked, expected_sha))
                .map_err(|e| (parked.to_path_buf(), e))?;
            Ok(None)
        },
    )
}

const PATIENCE: u32 = if cfg!(test) { 12 } else { SETTLE_RETRIES };

fn patient<T>(mut step: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut tries = 0;
    loop {
        match step() {
            Err(e) if tries < PATIENCE && closing::busy(&e) => {
                tries += 1;
                fs_ops::sleep_retry(SETTLE_DELAY);
            }
            other => return other,
        }
    }
}

fn folder_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        std::os::windows::fs::FileTypeExt::is_symlink_dir(&meta.file_type())
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

/// Removes a single regular file, symlink, or symlink-dir (never recurses).
fn remove_single_entry(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    match patient(|| {
        if folder_link(&meta) || meta.is_dir() {
            fs_ops::remove_dir(path)
        } else {
            fs_ops::remove_file(path)
        }
    }) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

// Report the target without traversing it. A relative link is interpreted
// from its containing folder, even when its target no longer exists.
fn kept_link_target(path: &Path) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        let target = fs::read_link(path)?;
        Ok(path.parent().unwrap_or(Path::new("")).join(target))
    }
    #[cfg(windows)]
    {
        fs::canonicalize(path)
    }
}

/// Bottom-up removal for non-install user-opt-in trees (explicitly requested
/// profile deletion and Windows AppContainer package folders). Never follows
/// symlinks/junctions at any depth, removes only the link entry itself, records
/// every linked target in `kept`, and never calls `fs::remove_dir_all`.
pub fn remove_non_install_tree_collecting_kept(
    path: &Path,
    kept: &mut Vec<PathBuf>,
) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    if super::owned_tree::is_symlink_or_reparse(&meta) {
        if let Ok(target) = kept_link_target(path) {
            kept.push(target);
        }
        return remove_single_entry(path);
    }
    if !meta.is_dir() {
        return remove_single_entry(path);
    }
    let mut stack = vec![(path.to_owned(), false)];
    while let Some((cur, expanded)) = stack.pop() {
        if expanded {
            match patient(|| fs_ops::remove_dir(&cur)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                other => other?,
            }
            continue;
        }
        stack.push((cur.clone(), true));
        let entries = match fs::read_dir(&cur) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            other => other?,
        };
        for entry in entries {
            let p = entry?.path();
            let m = match fs::symlink_metadata(&p) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                other => other?,
            };
            if super::owned_tree::is_symlink_or_reparse(&m) {
                if let Ok(target) = kept_link_target(&p) {
                    kept.push(target);
                }
                remove_single_entry(&p)?;
            } else if !m.is_dir() {
                remove_single_entry(&p)?;
            } else {
                stack.push((p, false));
            }
        }
    }
    Ok(())
}

/// What there is to tell after deleting a data folder.
#[derive(Debug, Default)]
pub struct DeletedData {
    /// Where the links in it lead: only the links are gone. Also a file with
    /// the folder's name, which stays.
    pub kept: Vec<PathBuf>,
    /// What could not be deleted, and why.
    pub left: Vec<(PathBuf, io::Error)>,
}

/// Deletes an app's whole data folder, once the user has asked for it. Links
/// are not followed, and what cannot be deleted does not keep the rest.
pub fn delete_data_folder(folder: &Path) -> DeletedData {
    let mut told = DeletedData::default();
    if let Ok(meta) = fs::symlink_metadata(folder)
        && !meta.is_dir()
        && !meta.file_type().is_symlink()
    {
        told.kept.push(folder.to_owned());
        return told;
    }
    // Wait for all files in use together, not for each in turn.
    let mut tries = 0;
    loop {
        told.left = delete_data_once(folder, &mut told.kept);
        let waiting = |(_, e): &(PathBuf, io::Error)| {
            closing::busy(e) || e.kind() == io::ErrorKind::DirectoryNotEmpty
        };
        if tries == PATIENCE || !told.left.iter().any(waiting) {
            return told;
        }
        tries += 1;
        fs_ops::sleep_retry(SETTLE_DELAY);
    }
}

/// Deletes all it can and returns the rest. A folder that stays only because
/// of something in it is not listed.
fn delete_data_once(folder: &Path, kept: &mut Vec<PathBuf>) -> Vec<(PathBuf, io::Error)> {
    let mut left = Vec::new();
    let mut holding = std::collections::HashSet::new();
    let mut stack = vec![(folder.to_owned(), false)];
    while let Some((path, emptied)) = stack.pop() {
        let stays = holding.contains(&path);
        let result = if stays {
            Ok(())
        } else if emptied {
            delete_data_entry(&path)
        } else {
            match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
                Ok(meta) if meta.is_dir() => fs::read_dir(&path)
                    .and_then(|entries| {
                        entries
                            .map(|entry| Ok((entry?.path(), false)))
                            .collect::<io::Result<Vec<_>>>()
                    })
                    .map(|entries| {
                        stack.push((path.clone(), true));
                        stack.extend(entries);
                    }),
                Ok(meta) => {
                    // Any other reparse point, such as a file that is only in
                    // the cloud, leads nowhere else.
                    let target = (meta.file_type().is_symlink())
                        .then(|| kept_link_target(&path).ok())
                        .flatten();
                    delete_data_entry(&path).map(|()| kept.extend(target))
                }
            }
        };
        if (stays || result.is_err())
            && let Some(parent) = path.parent()
        {
            holding.insert(parent.to_owned());
        }
        if let Err(e) = result {
            left.push((path, e));
        }
    }
    left
}

/// Deletes one file, link or empty folder, even if it is read-only.
fn delete_data_entry(path: &Path) -> io::Result<()> {
    let delete = || {
        let meta = fs::symlink_metadata(path)?;
        let remove = || {
            if folder_link(&meta) || meta.is_dir() {
                fs_ops::remove_dir(path)
            } else {
                fs_ops::remove_file(path)
            }
        };
        #[cfg(windows)]
        if meta.permissions().readonly() {
            match fs_ops::remove_read_only(path) {
                // Windows or the drive cannot do that: below is the old way.
                Err(e) if matches!(e.raw_os_error(), Some(1 | 50 | 87)) => {}
                other => return other,
            }
            let _pins = fs_ops::pin_parents(path)?;
            let mut writable = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)] // Only Windows.
            writable.set_readonly(false);
            fs::set_permissions(path, writable)?;
            return remove().inspect_err(|_| {
                let _ = fs::set_permissions(path, meta.permissions());
            });
        }
        remove()
    };
    match delete() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn remove_non_install_tree(path: &Path) -> io::Result<()> {
    let mut unused = Vec::new();
    remove_non_install_tree_collecting_kept(path, &mut unused)
}

/// Returns the app-level parent folder above `plan.profile` if `plan.profile`
/// sits inside `<base>/<App>/<sub...>` (for example `%LOCALAPPDATA%\Bareed\Desktop`
/// has app-level parent `%LOCALAPPDATA%\Bareed`).
fn profile_app_parent(plan: &Plan) -> Option<&Path> {
    let parent = plan.profile.parent()?;
    let name = parent.file_name()?.to_string_lossy();
    entry_name_eq(&name, &plan.config.paths.app_name, cfg!(windows)).then_some(parent)
}

/// Resolves every component below the known profile base down to `target` using
/// `symlink_metadata`, returning the first symlink or junction encountered so
/// callers NEVER traverse a link for update leftovers or profile deletion alike.
fn profile_path_has_link(plan: &Plan, target: &Path) -> Option<PathBuf> {
    let start = profile_app_parent(plan).unwrap_or(plan.profile.as_path());
    let check = |p: &Path| -> bool {
        fs::symlink_metadata(p).is_ok_and(|m| super::owned_tree::is_symlink_or_reparse(&m))
    };
    if check(start) {
        return Some(start.to_path_buf());
    }
    if let Ok(rel) = target.strip_prefix(start) {
        let mut cur = start.to_path_buf();
        for comp in rel.components() {
            cur.push(comp);
            if check(&cur) {
                return Some(cur);
            }
        }
    } else if check(target) {
        return Some(target.to_path_buf());
    }
    None
}

fn remove_profile_data(plan: &Plan) -> Result<Vec<PathBuf>, (PathBuf, io::Error)> {
    let profile = &plan.profile;
    let at = |path: &Path| {
        let path = path.to_owned();
        move |e| (path, e)
    };
    // Never traverse a symlink or junction at the app-level profile folder or
    // at `plan.profile` itself: with "Delete my data" on, remove ONLY the link
    // itself and report where the linked data still is.
    if let Some(app_parent) = profile_app_parent(plan) {
        match fs::symlink_metadata(app_parent) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(at(app_parent)(e)),
            Ok(meta) if super::owned_tree::is_symlink_or_reparse(&meta) => {
                let mut kept = Vec::new();
                if let Ok(target) = fs::canonicalize(app_parent) {
                    kept.push(target);
                }
                remove_single_entry(app_parent).map_err(at(app_parent))?;
                return Ok(kept);
            }
            Ok(_) => {}
        }
    }
    let meta = match fs::symlink_metadata(profile) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other.map_err(at(profile))?,
    };
    if super::owned_tree::is_symlink_or_reparse(&meta) {
        let mut kept = Vec::new();
        if let Ok(target) = fs::canonicalize(profile) {
            kept.push(target);
        }
        remove_single_entry(profile).map_err(at(profile))?;
        return Ok(kept);
    }
    if !meta.is_dir() {
        return Ok(vec![profile.to_owned()]);
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(profile).map_err(at(profile))? {
        names.push(entry.map_err(at(profile))?.file_name());
    }
    let mut kept = Vec::new();
    names.sort_by_key(|n| (n == "vault", n == "mail.rocks"));
    for name in &names {
        let path = profile.join(name);
        remove_non_install_tree_collecting_kept(&path, &mut kept).map_err(at(&path))?;
    }
    remove_single_entry(profile).map_err(at(profile))?;
    kept.sort();
    kept.dedup();
    Ok(kept)
}

fn remove_empty_parent(parent: &Path) {
    if plain(parent, true) {
        let _ = fs_ops::remove_dir(parent);
    }
}

/// Builds the G1 [`OwnedTreePolicy`] for removing an app or backup folder in
/// `uninstall.rs` using relative paths only (with Q2 embedded release doc
/// SHA-256 hashes so edited documents are NEVER deleted by name alone).
fn uninstall_tree_policy(cfg: &AppUninstallConfig, require_manifest: bool) -> OwnedTreePolicy {
    let mut policy = OwnedTreePolicy::for_app_paths(
        &cfg.paths,
        &cfg.uninstaller_name,
        &cfg.known_app_files,
        false,
    );
    policy.add_legacy_known_hashes_hex(
        cfg.legacy_doc_hashes
            .iter()
            .map(|(rel, hex)| (rel.as_str(), hex.as_str())),
    );
    policy
        .legacy_known_files
        .retain(|n| !entry_name_eq(n, &cfg.uninstaller_name, true));
    policy.require_manifest = require_manifest;
    policy
}

/// Check the app container before inspecting current or creating the install lock.
fn validate_install_root(plan: &Plan) -> Result<(), String> {
    let dir = &plan.dir;
    for path in dir
        .parent()
        .into_iter()
        .chain(std::iter::once(dir.as_path()))
    {
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(plan.unfinished(&[plan.item(path, &e)])),
            Ok(meta) if super::owned_tree::is_symlink_or_reparse(&meta) || !meta.is_dir() => {
                return Err(format!(
                    "Refusing to uninstall {}: installation folder is a link or not a directory.",
                    shown(path)
                ));
            }
            Ok(_) => {}
        }
    }
    Ok(())
}

fn random_token() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn park(path: &Path, worker_prefix: &str, worker: &Path, own: &[PathBuf]) -> io::Result<PathBuf> {
    let name = format!("{worker_prefix}{}.exe", random_token());
    let beside = worker.join(&name);
    if fs_ops::rename(path, &beside).is_ok() {
        return Ok(beside);
    }
    // <programs>/<App>/current/<Uninstaller>. When <App> is a link to another
    // drive, a folder of the user's own on that drive, or else its top, is on
    // the uninstaller's drive. The folder the link points to and the one
    // around it are not used: a folder left there would keep them, and the
    // link, from going.
    let base = path.ancestors().nth(2).ok_or(io::ErrorKind::NotFound)?;
    let mut places: Vec<PathBuf> = base.parent().map(Path::to_owned).into_iter().collect();
    if let Ok(real) = fs::canonicalize(base) {
        let top = real.ancestors().last().unwrap_or(&real);
        let allowed = |place: &Path| !place.starts_with(&real) && Some(place) != real.parent();
        for place in own.iter().filter_map(|p| fs::canonicalize(p).ok()) {
            if place.starts_with(top) && allowed(&place) && !places.contains(&place) {
                places.push(place);
            }
        }
        if !cfg!(test) && top != real && allowed(top) {
            places.push(top.to_owned());
        }
    }
    let mut last = io::Error::from(io::ErrorKind::NotFound);
    for place in places {
        let folder = place.join(format!("{worker_prefix}{}", random_token()));
        if let Err(e) = fs::create_dir(&folder) {
            last = e;
            continue;
        }
        let parked = folder.join(&name);
        match patient(|| fs_ops::rename(path, &parked)) {
            Ok(()) => return Ok(parked),
            Err(e) => {
                let _ = fs_ops::remove_dir(&folder);
                last = e;
            }
        }
    }
    Err(last)
}

fn unpark(parked: &Path, worker: &Path) {
    if let Some(folder) = parked.parent().filter(|f| *f != worker) {
        let _ = fs_ops::remove_dir(folder);
    }
}

fn current_running_image_digest(path: &Path) -> Option<[u8; 32]> {
    if !plain(path, false) {
        return None;
    }
    let cur = env::current_exe().ok()?;
    if same_path(&cur, path, false) {
        return super::owned_tree::sha256_regular_file(&cur).ok();
    }
    // Relocated Windows uninstallers run from a `%TEMP%\<worker_prefix>*` copy
    // of `<dir>\<uninstaller_name>`: verify same filename + identical SHA-256.
    let same_name = match (cur.file_name(), path.file_name()) {
        (Some(a), Some(b)) => {
            entry_name_eq(&a.to_string_lossy(), &b.to_string_lossy(), cfg!(windows))
        }
        _ => false,
    };
    if !same_name {
        return None;
    }
    // Only a matching basename can be a relocated copy. Avoid streaming
    // unrelated host binaries for every recovery attempt.
    let cur_sha = super::owned_tree::sha256_regular_file(&cur).ok()?;
    let path_sha = super::owned_tree::sha256_regular_file(path).ok()?;
    (path_sha == cur_sha).then_some(cur_sha)
}

#[derive(Debug, Default)]
struct FinishOutcome {
    parked: Option<PathBuf>,
    kept_uninstaller: Option<PathBuf>,
}

#[cfg(any(windows, test))]
fn capture_plan_registry_snapshot(plan: &Plan) -> Option<RegistryOwnershipSnapshot> {
    let parent = plan.scope.registry.as_deref()?;
    capture_owned_registry_snapshot(
        parent,
        &plan.config.registry_key,
        &plan.config.publisher,
        plan.config.paths.layout,
        &plan.dir,
        &plan.config.uninstaller_name,
    )
}

#[cfg(test)]
fn finish(
    plan: &Plan,
    kept_in_dir: bool,
    removed_any_in_dir: bool,
    expected_uninstaller_sha: Option<[u8; 32]>,
) -> Result<FinishOutcome, String> {
    #[cfg(any(windows, test))]
    let verified_registry = capture_plan_registry_snapshot(plan);
    finish_with_verified(
        plan,
        kept_in_dir,
        removed_any_in_dir,
        expected_uninstaller_sha,
        #[cfg(any(windows, test))]
        verified_registry.as_ref(),
    )
}

fn finish_with_verified(
    plan: &Plan,
    kept_in_dir: bool,
    removed_any_in_dir: bool,
    expected_uninstaller_sha: Option<[u8; 32]>,
    #[cfg(any(windows, test))] verified_registry: Option<&RegistryOwnershipSnapshot>,
) -> Result<FinishOutcome, String> {
    validate_install_root(plan)?;
    let dir = &plan.dir;
    let running = dir.join(&plan.config.uninstaller_name);
    let failed = |path: &Path, e: &io::Error| plan.unfinished(&[plan.item(path, e)]);

    let finalize_dir_and_registry = |allow_remove_dir: bool,
                                     kept_here: bool|
     -> Result<(), String> {
        let manifest_path = dir.join(super::owned_tree::INSTALL_MANIFEST);
        let mut parked_manifest: Option<PathBuf> = None;
        let proof = super::owned_tree::sha256_regular_file(&manifest_path)
            .ok()
            .filter(|_| {
                super::owned_tree::read_manifest(dir, super::owned_tree::DEFAULT_MAX_MANIFEST_BYTES)
                    .is_ok_and(|m| m.is_some())
            });
        if allow_remove_dir && !kept_here && proof.is_some() && plain(&manifest_path, false) {
            let tmp = dir
                .parent()
                .unwrap_or(dir)
                .join(format!(".maktab-manifest-park-{}", random_token()));
            if patient(|| fs_ops::rename(&manifest_path, &tmp)).is_ok() {
                parked_manifest = Some(tmp);
            }
        }
        let restore_manifest = |pm: &Option<PathBuf>| {
            if let Some(p) = pm {
                let _ = fs::create_dir(dir);
                let _ = patient(|| fs_ops::rename(p, &manifest_path));
            }
        };
        if allow_remove_dir
            && let Err(e) = match fs::symlink_metadata(dir) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
                Ok(_) => match patient(|| fs_ops::remove_dir(dir)) {
                    Ok(()) => Ok(()),
                    // X3: When unknown user files were intentionally kept in `dir`,
                    // leave `dir` intact holding them instead of rolling back.
                    Err(e)
                        if kept_here
                            && (e.kind() == io::ErrorKind::DirectoryNotEmpty
                                || e.raw_os_error() == Some(145)) =>
                    {
                        Ok(())
                    }
                    Err(e) => Err(e),
                },
            }
        {
            restore_manifest(&parked_manifest);
            return Err(failed(dir, &e));
        }
        #[cfg(any(windows, test))]
        if let Some(parent) = &plan.scope.registry
            && let Some(expected_snap) = verified_registry
            && &read_registry_snapshot(parent, &plan.config.registry_key) == expected_snap
            && let Err(e) = registry::delete(parent, &plan.config.registry_key)
        {
            restore_manifest(&parked_manifest);
            let _ = register(&plan.config, dir, &plan.scope);
            let reason = plan.reason(&e);
            if plan.config.paths.app_name == "Bareed" {
                return Err((plan.say)(
                    "Bareed could not be taken off the list of installed apps. {0}",
                    &reason,
                ));
            }
            return Err(format!(
                "{} could not be taken off the list of installed apps. {reason}",
                plan.config.paths.app_name
            ));
        }
        if let (Some(p), Some(digest)) = (parked_manifest, proof) {
            fs_ops::remove_verified(&p, digest).map_err(|e| failed(&p, &e))?;
        }
        Ok(())
    };

    if let Some(expected_sha) = expected_uninstaller_sha {
        let mut finalize_err_msg: Option<String> = None;
        let res = super::owned_tree::park_verify_and_finalize(
            &running,
            Some(expected_sha),
            |_| true,
            |src| {
                park(
                    src,
                    &plan.config.worker_prefix,
                    &plan.worker,
                    &plan.scope.own,
                )
            },
            |parked| unpark(parked, &plan.worker),
            |parked| {
                if let Err(msg) = finalize_dir_and_registry(true, kept_in_dir) {
                    finalize_err_msg = Some(msg);
                    return Err((dir.to_owned(), io::Error::other("finish failed")));
                }
                let gone = fs_ops::remove_verified(parked, expected_sha).is_ok();
                if gone {
                    unpark(parked, &plan.worker);
                }
                Ok((!gone).then(|| parked.to_path_buf()))
            },
        );
        match res {
            Ok(super::owned_tree::VerifiedParkRemove::Removed(parked)) => {
                return Ok(FinishOutcome {
                    parked,
                    kept_uninstaller: None,
                });
            }
            Ok(super::owned_tree::VerifiedParkRemove::AlreadyGone) => {
                finalize_dir_and_registry(removed_any_in_dir, kept_in_dir)?;
                return Ok(FinishOutcome::default());
            }
            Ok(super::owned_tree::VerifiedParkRemove::Kept) => {
                // File was modified after the check (TOCTOU): restored intact
                // inside `dir`. Leave `dir` untouched and report `running`.
                finalize_dir_and_registry(false, true)?;
                return Ok(FinishOutcome {
                    parked: None,
                    kept_uninstaller: Some(running),
                });
            }
            Err((p, e)) => {
                if let Some(msg) = finalize_err_msg {
                    return Err(msg);
                }
                return Err(failed(&p, &e));
            }
        }
    }

    finalize_dir_and_registry(removed_any_in_dir, kept_in_dir)?;
    Ok(FinishOutcome::default())
}

/// Typed uninstall error preserving [`closing::EXIT_CLOSE_MANUALLY`] (`7`)
/// across quiet and interactive uninstall entry points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UninstallError {
    MustCloseManually(String),
    Cancelled,
    Other(String),
}

impl UninstallError {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::MustCloseManually(_) => closing::EXIT_CLOSE_MANUALLY,
            Self::Cancelled | Self::Other(_) => 1,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::MustCloseManually(m) | Self::Other(m) => m,
            Self::Cancelled => CANCELLED,
        }
    }
}

impl std::fmt::Display for UninstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for UninstallError {}

/// Executes `plan`, closing a running copy cooperatively via the shared
/// `closing::close_app` routine, removing program files, shortcuts, staged
/// updates, optional user profile data, optional Windows AppContainer profiles,
/// and the Installed apps entry (rolling back on failure).
pub fn run(
    plan: &Plan,
    cancel: &AtomicBool,
    limit: Option<Duration>,
    notify: impl FnMut(&str, bool),
) -> Result<Done, String> {
    let gate = CancelGate::new();
    if cancel.load(Ordering::Acquire) {
        let _ = gate.request_cancel();
    }
    run_with_gate_inner(plan, &gate, Some(cancel), limit, false, || {}, notify)
        .map_err(|e| e.message().to_owned())
}

/// G2/W5: Same as [`run`], coordinated through one atomic [`CancelGate`]
/// (`Preparing -> Cancelled | Committing`) checked immediately before the very
/// first deletion or move. For an uninstaller with windows: the process that
/// started it goes on until [`Done::launcher`] is finished.
pub fn run_with_gate(
    plan: &Plan,
    gate: &CancelGate,
    limit: Option<Duration>,
    notify: impl FnMut(&str, bool),
) -> Result<Done, String> {
    run_with_gate_inner(plan, gate, None, limit, true, || {}, notify)
        .map_err(|e| e.message().to_owned())
}

/// Typed variant of [`run_with_gate`] preserving [`UninstallError::MustCloseManually`]
/// (exit code `7`) for quiet and interactive uninstallers alike.
pub fn run_with_gate_typed(
    plan: &Plan,
    gate: &CancelGate,
    limit: Option<Duration>,
    notify: impl FnMut(&str, bool),
) -> Result<Done, UninstallError> {
    run_with_gate_inner(plan, gate, None, limit, false, || {}, notify)
}

fn run_with_gate_inner(
    plan: &Plan,
    gate: &CancelGate,
    legacy_cancel: Option<&AtomicBool>,
    limit: Option<Duration>,
    keep_launcher: bool,
    before_commit_hook: impl FnOnce(),
    mut notify: impl FnMut(&str, bool),
) -> Result<Done, UninstallError> {
    let dir = &plan.dir;
    let base = dir.parent().unwrap_or(dir);
    let mut done = Done::default();
    if legacy_cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        let _ = gate.request_cancel();
    }
    validate_install_root(plan).map_err(UninstallError::Other)?;
    // G3/G4: Take the permanent install lock and close any running copy through
    // the ONE shared `closing::close_app` routine across EVERY uninstall path.
    let _lock = if base.is_dir() {
        let lock = closing::close_app(&plan.config.paths, dir, gate, true, limit, &mut notify)
            .map_err(|e| match e {
                closing::CloseError::MustCloseManually(m) => {
                    UninstallError::MustCloseManually(plan.explain_str(&m))
                }
                closing::CloseError::Cancelled => UninstallError::Cancelled,
                other => UninstallError::Other(plan.explain_str(&other.into_message())),
            })?;
        Some(lock)
    } else {
        None
    };
    // X3: Validate installation root under the lock before deleting or parking.
    validate_install_root(plan).map_err(UninstallError::Other)?;

    if legacy_cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        let _ = gate.request_cancel();
    }
    before_commit_hook();
    // G2/W5: Atomic commit boundary immediately before the first deletion/move.
    if !gate.begin_commit() {
        return Err(UninstallError::Cancelled);
    }
    let removing_msg = format!("Removing {}...", plan.config.paths.app_name);
    notify(&removing_msg, false);
    let mut left = Vec::new();
    let mut kept_unknown = Vec::new();
    let (entries, list_errors) = program_files_checked(&plan.config, base);
    for (bad_path, err) in list_errors {
        left.push(plan.item(&bad_path, &err));
    }
    let dir_name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for path in entries.into_iter().filter(|p| {
        let same_as_dir = p == dir
            || p.file_name()
                .is_some_and(|n| entry_name_eq(&n.to_string_lossy(), &dir_name, cfg!(windows)));
        !same_as_dir
    }) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some(kind) = classify_program_entry(&plan.config, base, &name) else {
            continue;
        };
        match kind {
            ProgramEntryKind::StateFile => {
                if !plain(&path, false) {
                    continue;
                }
                #[cfg(windows)]
                {
                    // A name alone cannot distinguish a user's file from a quit
                    // lock or a setup failure note. Recovery launchers are Linux-only.
                    let paths = &plan.config.paths;
                    let removed = if entry_name_eq(&name, &format!(".{}-quit", paths.stem), true) {
                        fs_ops::remove_verified(&path, super::owned_tree::sha256_bytes(b"")).is_ok()
                    } else {
                        entry_name_eq(&name, &format!(".{}-update-failed", paths.stem), true)
                            && paths.take_failure(dir).is_some()
                    };
                    if !removed {
                        kept_unknown.push(path);
                    }
                }
                #[cfg(not(windows))]
                if let Err(e) = remove_single_entry(&path) {
                    left.push(plan.item(&path, &e));
                }
            }
            ProgramEntryKind::StageDir => {
                if !plain(&path, true) {
                    continue;
                }
                // Q1: Use THE single shared stage cleanup checking the payload
                // root (`app/`), never legacy-deleting nested files or manifests!
                let policy = uninstall_tree_policy(&plan.config, false);
                match super::owned_tree::clean_stage_dir(&path, "app", &policy) {
                    Ok(out) => kept_unknown.extend(out.kept),
                    Err(OwnedTreeError::UnsafeRoot(p)) => kept_unknown.push(p),
                    Err(OwnedTreeError::Io {
                        path: bad,
                        source: e,
                        ..
                    }) => left.push(plan.item(&bad, &e)),
                }
            }
            ProgramEntryKind::ManagedDir => {
                if !plain(&path, true) {
                    continue;
                }
                let policy = uninstall_tree_policy(&plan.config, false);
                match remove_owned_tree(&path, &policy) {
                    Ok(out) => kept_unknown.extend(out.kept),
                    Err(OwnedTreeError::UnsafeRoot(p)) => kept_unknown.push(p),
                    Err(OwnedTreeError::Io {
                        path: bad,
                        source: e,
                        ..
                    }) => left.push(plan.item(&bad, &e)),
                }
            }
            ProgramEntryKind::ExtraDir => {
                // Only touch extra directories (such as `providers`) when they
                // are a real plain directory with a valid `.maktab-manifest`;
                // leave plain files, links, and unmanifested empty or user dirs
                // completely intact!
                if !plain(&path, true) {
                    continue;
                }
                let mut policy = uninstall_tree_policy(&plan.config, true);
                policy.prune_empty_without_manifest = false;
                match remove_owned_tree(&path, &policy) {
                    Ok(out) => kept_unknown.extend(out.kept),
                    Err(OwnedTreeError::UnsafeRoot(p)) => kept_unknown.push(p),
                    Err(OwnedTreeError::Io {
                        path: bad,
                        source: e,
                        ..
                    }) => left.push(plan.item(&bad, &e)),
                }
            }
        }
    }
    let mut kept_in_dir = false;
    let mut removed_any_in_dir = false;
    // Verify shortcut targets and registry ownership by volume serial + file ID
    // BEFORE removing `dir` / `<App>.exe`, while every live target still exists
    // on disk, and pin their digests / values to re-check at deletion time.
    let exe_path = plan.config.paths.executable(dir);
    let link_name = format!("{}.lnk", plan.config.paths.app_name);
    let checked_shortcuts: Vec<(PathBuf, [u8; 32])> = plan
        .start_menu
        .iter()
        .chain(plan.scope.desktop.iter())
        .filter_map(|folder| {
            let link = folder.join(&link_name);
            shortcut_digest_if_opens(&link, &exe_path).map(|sha| (link, sha))
        })
        .collect();
    #[cfg(any(windows, test))]
    let verified_registry = capture_plan_registry_snapshot(plan);

    let mut policy = uninstall_tree_policy(&plan.config, false);
    let receipt = if plan.config.paths.app_name == "Bareed" && plain(dir, true) {
        super::owned_tree::apply_bareed_receipt(dir, None, "Bareed.exe", &mut policy)
    } else {
        None
    };
    let running_path = dir.join(&plan.config.uninstaller_name);
    // A manifest or receipt supersedes the worker's identity. Only a
    // pre-record installation can fall back to the running image.
    let expected_uninstaller_sha = if !plain(&running_path, false) {
        None
    } else if matches!(fs::symlink_metadata(dir.join(super::owned_tree::INSTALL_MANIFEST)), Err(e) if e.kind() == io::ErrorKind::NotFound)
    {
        if policy.legacy_known_files.is_empty() {
            policy.legacy_known_hashes.iter().find_map(|(name, hash)| {
                (name.eq_ignore_ascii_case(&plan.config.uninstaller_name)
                    && super::owned_tree::sha256_regular_file(&running_path).ok() == Some(*hash))
                .then_some(*hash)
            })
        } else {
            current_running_image_digest(&running_path)
        }
    } else if let Some(expected) =
        super::owned_tree::manifest_expected_digest(dir, &plan.config.uninstaller_name)
    {
        // Fast non-destructive check: if readable right now and ALREADY
        // modified, treat as unproven so `remove_owned_tree` keeps both the
        // file AND `.maktab-manifest` (N1). If unreadable (e.g. SharingViolation
        // when locked), keep `Some(expected)` so `finish` surfaces the lock error.
        match super::owned_tree::sha256_regular_file(&running_path) {
            Ok(actual) if actual != expected => None,
            _ => Some(expected),
        }
    } else {
        None
    };
    let skip_uninstaller = expected_uninstaller_sha.is_some();
    let dir_had_manifest = dir.join(super::owned_tree::INSTALL_MANIFEST).is_file();
    if left.is_empty() && dir.exists() {
        if skip_uninstaller {
            policy.skip_names = vec![plan.config.uninstaller_name.clone()];
            policy.remove_root_if_empty = false;
        }
        match remove_owned_tree(dir, &policy) {
            Ok(out) => {
                kept_in_dir = !out.kept.is_empty();
                removed_any_in_dir = dir_had_manifest || out.removed_files > 0;
                kept_unknown.extend(out.kept);
            }
            Err(OwnedTreeError::UnsafeRoot(p)) => {
                return Err(UninstallError::Other(format!(
                    "Refusing to uninstall {}: installation folder is a link.",
                    shown(&p)
                )));
            }
            Err(OwnedTreeError::Io {
                path, source: e, ..
            }) => left.push(plan.item(&path, &e)),
        }
    }
    if !left.is_empty() {
        return Err(UninstallError::Other(plan.unfinished(&left)));
    }
    kept_unknown.sort();
    kept_unknown.dedup();
    for unknown in &kept_unknown {
        done.problems
            .push(format!("Kept unknown file: {}", shown(unknown)));
    }
    done.kept.extend(kept_unknown);
    for (path, expected_sha) in checked_shortcuts {
        match remove_verified_shortcut(&path, expected_sha) {
            Ok(super::owned_tree::VerifiedParkRemove::Removed(_))
            | Ok(super::owned_tree::VerifiedParkRemove::AlreadyGone) => {}
            Ok(super::owned_tree::VerifiedParkRemove::Kept) => {
                done.problems
                    .push(format!("Kept unknown file: {}", shown(&path)));
                done.kept.push(path);
            }
            Err((bad, e)) => done.problems.push(plan.item(&bad, &e)),
        }
    }
    let updates = plan.profile.join("updates");
    if !plan.delete_data
        && profile_path_has_link(plan, &updates).is_none()
        && let Ok(_pins) = fs_ops::pin_parents(&updates)
        && let Some((path, digest)) = recorded_update(&plan.config.paths.app_name, &updates)
        && let Ok(_parents) = fs_ops::pin_parents(&path)
        && (!super::install_paths::verify_signed_by_publisher(
            &path,
            super::install_paths::OFFICIAL_SIGNING_PUBLISHER,
        ) || fs_ops::remove_verified(&path, digest).is_err())
    {
        done.problems
            .push(format!("Kept unverified update: {}", shown(&path)));
        done.kept.push(path);
    }
    if plan.delete_data {
        let profile_kept = remove_profile_data(plan)
            .map_err(|(path, e)| UninstallError::Other(plan.unfinished(&[plan.item(&path, &e)])))?;
        done.kept.extend(profile_kept);
        if let Some(parent) = plan.profile.parent() {
            remove_empty_parent(parent);
        }
    }
    let container_list = containers(
        plan.config.app_container.as_deref(),
        plan.packages.as_deref(),
    );
    #[cfg(windows)]
    if plan.scope.container {
        for name in &container_list {
            if let Err(hr) = delete_container(name) {
                let answer = (plan.say)("Windows answered {0}.", &format!("0x{hr:08X}"));
                done.problems.push((plan.say)(
                    "Unable to delete the attachment viewer's container. {0}",
                    &answer,
                ));
            }
        }
    }
    if let Some(packages) = &plan.packages {
        for name in &container_list {
            let leftover = packages.join(name);
            if plain(&leftover, true)
                && let Err(e) = remove_non_install_tree(&leftover)
            {
                done.problems.push(plan.item(&leftover, &e));
            }
        }
    }
    let finished = finish_with_verified(
        plan,
        kept_in_dir,
        removed_any_in_dir,
        expected_uninstaller_sha,
        #[cfg(any(windows, test))]
        verified_registry.as_ref(),
    )
    .map_err(UninstallError::Other)?;
    #[cfg(any(windows, test))]
    if let Some(parent) = &plan.scope.registry
        && registry::entry_present(parent, &plan.config.registry_key)
    {
        done.problems.push(format!(
            "Kept Installed apps entry: {}",
            plan.config.registry_key
        ));
    }
    if let Some((path, digest)) = receipt
        && fs_ops::remove_verified(&path, digest).is_err()
    {
        done.problems
            .push(format!("Kept unknown file: {}", shown(&path)));
        done.kept.push(path);
    }
    done.parked = finished.parked;
    #[cfg(windows)]
    if let Some(mut launcher) = Launcher::observe(plan, &mut done, expected_uninstaller_sha) {
        if keep_launcher {
            done.launcher = Some(launcher);
        } else {
            let (parked, recovery) = launcher.finish();
            done.parked = parked;
            if let Some(path) = recovery {
                done.problems
                    .push(format!("Kept unknown file: {}", shown(&path)));
                done.kept.push(path);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = keep_launcher;
    if let Some(path) = &done.parked {
        done.problems
            .push(format!("Kept in-use uninstaller: {}", shown(path)));
        done.kept.push(path.clone());
    }
    if let Some(kept_uninst) = finished.kept_uninstaller {
        done.problems
            .push(format!("Kept unknown file: {}", shown(&kept_uninst)));
        done.kept.push(kept_uninst);
    }
    // On Unix keep the permanent inode. Windows can exclude all waiters.
    #[cfg(windows)]
    if plan.config.paths.layout == InstallLayout::Versioned
        && dir
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(std::ffi::OsStr::new("current")))
        && base.file_name().is_some_and(|name| {
            name.eq_ignore_ascii_case(std::ffi::OsStr::new(&plan.config.paths.app_name))
        })
        && let Some(lock) = _lock
        && let Ok(id) = file_id(&lock)
    {
        drop(lock);
        // A scanner can hold the file for a moment. An installer that is
        // waiting keeps it for longer, and then the lock is still in use.
        let path = plan.config.paths.lock_path(dir);
        if super::owned_tree::patient(|| retire_unused_lock(&path, id)).is_ok() {
            let _ = super::owned_tree::patient(|| fs_ops::remove_dir(base));
        }
    }
    #[cfg(windows)]
    // Only a live uninstall changes shell associations. A synchronous flush
    // in an isolated recovery test would wait for every desktop listener.
    if plan.scope.registry.as_deref() == Some(UNINSTALL_KEY) {
        unsafe {
            use windows_sys::Win32::UI::Shell::{
                SHCNE_ASSOCCHANGED, SHCNF_FLUSH, SHCNF_IDLIST, SHChangeNotify,
            };
            SHChangeNotify(
                SHCNE_ASSOCCHANGED as i32,
                SHCNF_IDLIST | SHCNF_FLUSH,
                std::ptr::null(),
                std::ptr::null(),
            );
        }
    }
    for problem in &done.problems {
        eprintln!("{} uninstall: {problem}", plan.config.paths.app_name);
    }
    Ok(done)
}

/// After all work is done, retire only the exact empty lock if alone.
/// Any waiting installer already has it open, preventing this exclusive open.
#[cfg(windows)]
fn retire_unused_lock(path: &Path, id: FileIdentity) -> io::Result<()> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::*;
    let _pins = fs_ops::pin_parents(path)?;
    let mut entries = fs::read_dir(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    if entries
        .next()
        .transpose()?
        .is_none_or(|item| item.path() != path)
        || entries.next().is_some()
    {
        return Err(io::ErrorKind::DirectoryNotEmpty.into());
    }
    let file = fs::File::options()
        .access_mode(FILE_READ_ATTRIBUTES | DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(0)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.len() != 0
        || super::owned_tree::is_symlink_or_reparse(&meta)
        || file_id(&file)? != id
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: mark only the inspected, exclusively open file for deletion.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(test, windows))]
#[test]
fn a_briefly_held_lock_is_retried_and_a_used_one_is_left() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap().join("Bareed");
    fs::create_dir(&base).unwrap();
    let path = base.join(".bareed-install.lock");
    let id = file_id(&fs::File::create(&path).unwrap()).unwrap();
    let held = fs::File::open(&path).unwrap();
    assert!(super::closing::busy(
        &retire_unused_lock(&path, id).unwrap_err()
    ));
    let scanner = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(held);
    });
    super::owned_tree::patient(|| retire_unused_lock(&path, id)).unwrap();
    scanner.join().unwrap();
    assert!(!path.exists());
    // A new lock is not the one the uninstaller held, so it stays.
    fs::write(&path, b"").unwrap();
    let replacement = file_id(&fs::File::open(&path).unwrap()).unwrap();
    if replacement != id {
        assert!(retire_unused_lock(&path, id).is_err());
        assert!(path.exists());
    }
}

/// Retain the volume and file identity across the launcher exit. A replacement
/// must survive even if it has identical contents.
#[cfg(any(windows, test))]
fn observe_image(path: &Path) -> Option<fs::File> {
    let _pins = fs_ops::pin_parents(path).ok()?;
    let file = open_leaf_no_follow(path).ok()?;
    let meta = file.metadata().ok()?;
    (meta.is_file() && !super::owned_tree::is_symlink_or_reparse(&meta)).then_some(file)
}

#[cfg(windows)]
fn completion_name(token: &str) -> Vec<u16> {
    format!(r"Local\MaktabUninstall-{token}")
        .encode_utf16()
        .chain([0])
        .collect()
}

/// Wait on the worker process itself as well as a one-use commit event.
/// A crash or an inherited pipe in a grandchild cannot strand the launcher.
#[cfg(windows)]
pub fn wait_for_uninstall(command: &mut std::process::Command) -> io::Result<i32> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{Foundation::*, System::Threading::*};
    let token = random_token();
    let name = completion_name(&token);
    // SAFETY: null security attributes make the handle non-inheritable.
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
    if event.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful CreateEventW returns an owned handle.
    let event = unsafe { OwnedHandle::from_raw_handle(event) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let mut child = command.env("MAKTAB_UNINSTALL_EVENT", token).spawn()?;
    let handles = [child.as_raw_handle(), event.as_raw_handle()];
    // SAFETY: both handles remain live until this wait returns. Prefer the
    // actual process result if both are signalled.
    let result = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
    if result == WAIT_OBJECT_0 + 1 {
        // Windows reaps the worker when the last process handle closes.
        drop(child);
        return Ok(0);
    }
    Ok(child.wait()?.code().unwrap_or(1))
}

/// Release the launcher only after removal and unregister have succeeded.
/// On timeout the normal verified cleanup still reports any retained image.
#[cfg(windows)]
pub fn release_launcher(pid: u32) {
    use windows_sys::Win32::{Foundation::CloseHandle, System::Threading::*};
    let Ok(token) = env::var("MAKTAB_UNINSTALL_EVENT") else {
        return;
    };
    if token.len() != 32 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    let name = completion_name(&token);
    // SAFETY: acquire the process handle before signalling to avoid PID reuse.
    // Both successful opens have exactly one matching close.
    unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !process.is_null() {
            let event = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
            if !event.is_null() {
                if SetEvent(event) != 0 {
                    WaitForSingleObject(process, 15000);
                }
                CloseHandle(event);
            }
            CloseHandle(process);
        }
    }
}

/// Copies the running uninstaller to `%TEMP%` when invoked from inside the
/// install tree and waits for the commit signal or the failure exit code.
#[cfg(windows)]
pub fn relocate(cfg: &AppUninstallConfig, dir: &Path) -> io::Result<Option<i32>> {
    let exe = env::current_exe()?;
    let base = dir.parent().unwrap_or(dir);
    let inside = match (exe.canonicalize(), base.canonicalize()) {
        (Ok(exe), Ok(base)) => exe.starts_with(base),
        _ => false,
    };
    if !inside {
        return Ok(None);
    }
    sweep_workers(&cfg.worker_prefix);
    let folder = env::temp_dir().join(format!("{}{}", cfg.worker_prefix, random_token()));
    fs::create_dir(&folder)?;
    let copy = folder.join(&cfg.uninstaller_name);
    let expected = super::owned_tree::sha256_regular_file(&exe)?;
    fs_ops::copy(&exe, &copy)?;
    if super::owned_tree::sha256_regular_file(&copy)? != expected {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut command = crate::update::command_without_console(&copy);
    command
        .env("MAKTAB_UNINSTALL_PARENT", std::process::id().to_string())
        .args(env::args_os().skip(1))
        .current_dir(env::temp_dir());
    let status = wait_for_uninstall(&mut command)?;
    // After success the worker still runs and stays for a later sweep.
    if fs_ops::remove_verified(&copy, expected).is_ok() {
        let _ = fs_ops::remove_dir(&folder);
    }
    sweep_workers(&cfg.worker_prefix);
    Ok(Some(status))
}

#[cfg(windows)]
fn worker_dir(worker_prefix: &str) -> Option<PathBuf> {
    let folder = env::current_exe().ok()?.parent()?.to_owned();
    folder
        .file_name()?
        .to_string_lossy()
        .starts_with(worker_prefix)
        .then_some(folder)
}

#[cfg(all(windows, test))]
fn system_folder() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let mut buffer = [0u16; 260];
    let n = unsafe {
        windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(
            buffer.as_mut_ptr(),
            buffer.len() as u32,
        )
    } as usize;
    (n > 0 && n < buffer.len()).then(|| std::ffi::OsString::from_wide(&buffer[..n]).into())
}

/// The last thing a worker does. A running program cannot delete its own file,
/// and Windows drops a deletion that is due when the program ends. So the file
/// gets a name that proves whose it is, for [`sweep_workers`], and the worker's
/// own folder goes now.
/// Never enqueue path-based deletions for a future logon or reboot.
#[cfg(windows)]
pub fn leave(worker_prefix: &str, _parked: Option<&Path>, _run_once: Option<&str>) {
    let Ok(me) = env::current_exe() else { return };
    let Some(parent) = me.parent() else { return };
    let folder = worker_dir(worker_prefix);
    let temp = match &folder {
        Some(folder) => folder.parent().unwrap_or(folder),
        None => parent,
    };
    let same = |a: &Path, b: &Path| matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b);
    if !same(temp, &env::temp_dir()) {
        return;
    }
    let Ok(digest) = super::owned_tree::sha256_regular_file(&me) else {
        return;
    };
    let name = temp.join(ended_worker_name(worker_prefix, &digest));
    // An earlier uninstall of the same version.
    let _ = fs_ops::remove_verified(&name, digest);
    if fs_ops::rename(&me, &name).is_ok()
        && let Some(folder) = folder
    {
        let _ = patient(|| fs_ops::remove_dir(&folder));
    }
}

#[cfg(any(windows, test))]
fn ended_worker_name(worker_prefix: &str, digest: &[u8; 32]) -> String {
    let digest: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{worker_prefix}{digest}.exe")
}

/// Delete what earlier uninstallers of this app had to leave in the temp
/// folder. Only a file whose name is the digest of its content is ours; one
/// that still runs stays for the next time.
#[cfg(windows)]
pub fn sweep_workers(worker_prefix: &str) {
    sweep_workers_in(&env::temp_dir(), worker_prefix);
}

#[cfg(any(windows, test))]
fn sweep_workers_in(temp: &Path, worker_prefix: &str) {
    for entry in fs::read_dir(temp).into_iter().flatten().flatten() {
        let name = entry.file_name();
        // The prefix, 64 digits and ".exe".
        if name.len() == worker_prefix.len() + 68
            && name
                .to_str()
                .is_some_and(|name| name.starts_with(worker_prefix))
            && let Ok(digest) = super::owned_tree::sha256_regular_file(&entry.path())
            && name == *ended_worker_name(worker_prefix, &digest)
        {
            let _ = fs_ops::remove_verified(&entry.path(), digest);
        }
    }
}

/// Returns all Windows AppContainer names matching `base_container` (exact +
/// `<base_container>.*` per-process leftovers found under `packages`).
pub fn containers(base_container: Option<&str>, packages: Option<&Path>) -> Vec<String> {
    let Some(base) = base_container else {
        return Vec::new();
    };
    let mut found = vec![base.to_owned()];
    if let Some(Ok(entries)) = packages.map(fs::read_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name
                .strip_prefix(base)
                .and_then(|rest| rest.strip_prefix('.'))
                .is_some_and(|rest| !rest.is_empty())
            {
                found.push(name);
            }
        }
    }
    found
}

/// Deletes a Windows AppContainer profile by name, treating missing profiles as
/// already deleted.
#[cfg(windows)]
pub fn delete_container(name: &str) -> Result<(), u32> {
    use windows_sys::Win32::Security::Isolation::DeleteAppContainerProfile;
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let hr = unsafe { DeleteAppContainerProfile(wide.as_ptr()) };
    if hr >= 0 || matches!(hr as u32, 0x8007_0002 | 0x8007_0003 | 0x8007_0490) {
        return Ok(());
    }
    Err(hr as u32)
}

/// HKCU registry helpers via Win32 APIs in production, backed by an injectable
/// thread-local in-memory store in tests so NO test ever touches the real HKCU
/// registry on any machine.
#[cfg(any(windows, test))]
pub mod registry {
    use super::Value;
    #[cfg(all(windows, not(test)))]
    use std::ptr;
    use std::{
        cell::RefCell,
        collections::BTreeMap,
        io,
        sync::{Arc, Mutex},
    };
    #[cfg(all(windows, not(test)))]
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD,
        REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW,
        RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };

    /// Thread-local in-memory HKCU registry store used by tests.
    #[derive(Clone, Default)]
    pub struct MemoryRegistry {
        keys: Arc<Mutex<BTreeMap<String, BTreeMap<String, Value>>>>,
    }

    impl MemoryRegistry {
        pub fn new() -> Self {
            Self::default()
        }

        fn full_key(parent: &str, key: &str) -> String {
            format!("{}\\{}", parent.trim_end_matches('\\'), key).to_ascii_lowercase()
        }

        fn write(&self, parent: &str, key: &str, values: &[(&str, Value)]) {
            let mut map = self.keys.lock().unwrap();
            let entry = map.entry(Self::full_key(parent, key)).or_default();
            for (name, val) in values {
                entry.insert(name.to_ascii_lowercase(), val.clone());
            }
        }

        fn read(&self, parent: &str, key: &str, name: &str) -> Option<Value> {
            let map = self.keys.lock().unwrap();
            map.get(&Self::full_key(parent, key))?
                .get(&name.to_ascii_lowercase())
                .cloned()
        }

        fn delete(&self, parent: &str, key: &str) {
            let mut map = self.keys.lock().unwrap();
            let prefix = Self::full_key(parent, key);
            let child_prefix = format!("{prefix}\\");
            map.retain(|k, _| k != &prefix && !k.starts_with(&child_prefix));
        }
    }

    thread_local! {
        static MEMORY_REGISTRY: RefCell<Option<MemoryRegistry>> = const { RefCell::new(None) };
    }

    /// RAII guard installing an isolated in-memory registry on the current
    /// thread so tests never touch the real Windows HKCU registry.
    pub struct MemoryRegistryGuard {
        prev: Option<MemoryRegistry>,
    }

    impl Drop for MemoryRegistryGuard {
        fn drop(&mut self) {
            MEMORY_REGISTRY.with(|slot| {
                *slot.borrow_mut() = self.prev.take();
            });
        }
    }

    /// Installs a fresh in-memory registry on the current thread until the
    /// returned guard is dropped.
    pub fn use_memory_registry() -> MemoryRegistryGuard {
        let prev = MEMORY_REGISTRY.with(|slot| slot.borrow_mut().replace(MemoryRegistry::new()));
        MemoryRegistryGuard { prev }
    }

    #[cfg(all(windows, not(test)))]
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    #[cfg(all(windows, not(test)))]
    fn check(code: u32) -> io::Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(code as i32))
        }
    }

    pub fn write(parent: &str, key: &str, values: &[(&str, Value)]) -> io::Result<()> {
        let mem = MEMORY_REGISTRY.with(|slot| slot.borrow().clone());
        if let Some(reg) = mem {
            reg.write(parent, key, values);
            return Ok(());
        }
        #[cfg(test)]
        {
            panic!(
                "tests must never write to real HKCU (attempted {parent}\\{key}); install registry::use_memory_registry()"
            );
        }
        #[cfg(all(windows, not(test)))]
        {
            let path = wide(&format!(r"{parent}\{key}"));
            let mut handle: HKEY = ptr::null_mut();
            unsafe {
                check(RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    0,
                    ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    ptr::null(),
                    &mut handle,
                    ptr::null_mut(),
                ))?;
                let result = values.iter().try_for_each(|(name, value)| {
                    let name = wide(name);
                    check(match value {
                        Value::Text(text) => {
                            let data = wide(text);
                            RegSetValueExW(
                                handle,
                                name.as_ptr(),
                                0,
                                REG_SZ,
                                data.as_ptr().cast(),
                                (data.len() * 2) as u32,
                            )
                        }
                        Value::Number(n) => RegSetValueExW(
                            handle,
                            name.as_ptr(),
                            0,
                            REG_DWORD,
                            (&raw const *n).cast(),
                            4,
                        ),
                    })
                });
                RegCloseKey(handle);
                result
            }
        }
    }

    /// Treat unreadable keys as present so a skipped registration is reported.
    pub fn entry_present(parent: &str, key: &str) -> bool {
        if let Some(reg) = MEMORY_REGISTRY.with(|slot| slot.borrow().clone()) {
            return reg
                .keys
                .lock()
                .unwrap()
                .contains_key(&MemoryRegistry::full_key(parent, key));
        }
        #[cfg(test)]
        panic!("tests must use the memory registry");
        #[cfg(all(windows, not(test)))]
        {
            let path = wide(&format!(r"{parent}\{key}"));
            let mut handle: HKEY = ptr::null_mut();
            unsafe {
                use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
                let status = RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    0,
                    KEY_QUERY_VALUE,
                    &mut handle,
                );
                if status == ERROR_SUCCESS {
                    RegCloseKey(handle);
                }
                status != ERROR_FILE_NOT_FOUND
            }
        }
    }

    pub fn read(parent: &str, key: &str, name: &str) -> Option<Value> {
        let mem = MEMORY_REGISTRY.with(|slot| slot.borrow().clone());
        if let Some(reg) = mem {
            return reg.read(parent, key, name);
        }
        #[cfg(test)]
        {
            panic!(
                "tests must never read from real HKCU (attempted {parent}\\{key}\\{name}); install registry::use_memory_registry()"
            );
        }
        #[cfg(all(windows, not(test)))]
        {
            let path = wide(&format!(r"{parent}\{key}"));
            let name = wide(name);
            let mut handle: HKEY = ptr::null_mut();
            unsafe {
                if RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    0,
                    KEY_QUERY_VALUE,
                    &mut handle,
                ) != 0
                {
                    return None;
                }
                let (mut kind, mut size) = (0u32, 0u32);
                let mut value = None;
                if RegQueryValueExW(
                    handle,
                    name.as_ptr(),
                    ptr::null(),
                    &mut kind,
                    ptr::null_mut(),
                    &mut size,
                ) == 0
                {
                    let mut data = vec![0u8; size as usize];
                    if RegQueryValueExW(
                        handle,
                        name.as_ptr(),
                        ptr::null(),
                        &mut kind,
                        data.as_mut_ptr(),
                        &mut size,
                    ) == 0
                    {
                        value = match kind {
                            REG_DWORD if size == 4 => Some(Value::Number(u32::from_le_bytes(
                                data[..4].try_into().unwrap(),
                            ))),
                            REG_SZ => {
                                let units: Vec<u16> = data[..size as usize]
                                    .as_chunks::<2>()
                                    .0
                                    .iter()
                                    .map(|&c| u16::from_le_bytes(c))
                                    .collect();
                                Some(Value::Text(
                                    String::from_utf16_lossy(&units)
                                        .trim_end_matches('\0')
                                        .to_owned(),
                                ))
                            }
                            _ => None,
                        };
                    }
                }
                RegCloseKey(handle);
                value
            }
        }
    }

    pub fn delete(parent: &str, key: &str) -> io::Result<()> {
        let mem = MEMORY_REGISTRY.with(|slot| slot.borrow().clone());
        if let Some(reg) = mem {
            reg.delete(parent, key);
            return Ok(());
        }
        #[cfg(test)]
        {
            panic!(
                "tests must never delete from real HKCU (attempted {parent}\\{key}); install registry::use_memory_registry()"
            );
        }
        #[cfg(all(windows, not(test)))]
        {
            let path = wide(&format!(r"{parent}\{key}"));
            match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, path.as_ptr()) } {
                0 | 2 => Ok(()),
                code => check(code),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn launcher_returns_worker_failures_without_a_commit_signal() {
        const CODE: &str = "MAKTAB_TEST_UNINSTALL_EXIT";
        if let Ok(code) = env::var(CODE) {
            std::process::exit(code.parse().unwrap());
        }
        for code in [1, 7, 42, -1073741819] {
            let mut command = crate::update::command_without_console(env::current_exe().unwrap());
            command
                .arg("launcher_returns_worker_failures_without_a_commit_signal")
                .env(CODE, code.to_string());
            assert_eq!(wait_for_uninstall(&mut command).unwrap(), code);
        }
    }

    /// The whole uninstall with real processes and a copy of this program: the
    /// launcher runs from the app folder, its worker from the temp folder.
    #[cfg(windows)]
    #[test]
    fn the_launcher_waits_for_the_last_window() {
        const ROOT: &str = "MAKTAB_TEST_UNINSTALL_ROOT";
        const NAME: &str = "the_launcher_waits_for_the_last_window";
        let config = || {
            let mut cfg = AppUninstallConfig::bareed("0.6.57");
            cfg.worker_prefix = "BareedUninstall-".into();
            cfg
        };
        if let Some(root) = env::var_os(ROOT) {
            let root = PathBuf::from(root);
            let cfg = config();
            let dir = root.join("Programs/Bareed/current");
            if let Some(code) = relocate(&cfg, &dir).unwrap() {
                std::process::exit(code);
            }
            let plan = Plan {
                config: cfg.clone(),
                dir,
                profile: root.join("Profile"),
                packages: None,
                start_menu: None,
                worker: env::temp_dir(),
                delete_data: false,
                scope: Scope {
                    registry: None,
                    container: false,
                    desktop: None,
                    own: Vec::new(),
                },
                say: english,
            };
            let gate = CancelGate::new();
            let mut done = run_with_gate(&plan, &gate, None, |_, _| {}).unwrap();
            let problems = format!("{:?}", done.problems);
            fs::write(root.join("window.part"), problems).unwrap();
            fs::rename(root.join("window.part"), root.join("window")).unwrap();
            // The last window is open.
            while !root.join("close").exists() {
                std::thread::sleep(Duration::from_millis(20));
            }
            let left = done.launcher.take().unwrap().finish();
            fs::write(root.join("left"), format!("{left:?}")).unwrap();
            leave(&cfg.worker_prefix, None, None);
            std::process::exit(0);
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let root = PathBuf::from(root.to_str().unwrap().trim_start_matches(r"\\?\"));
        let cfg = config();
        let dir = root.join("Programs/Bareed/current");
        fixture(&cfg, &dir);
        let uninstaller = dir.join(&cfg.uninstaller_name);
        fs::copy(env::current_exe().unwrap(), &uninstaller).unwrap();
        crate::update::owned_tree::write_manifest(
            &dir,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        let temporary = root.join("Temp");
        fs::create_dir(&temporary).unwrap();
        let mut launcher = crate::update::command_without_console(&uninstaller)
            .args(["--exact", &format!("update::uninstall::tests::{NAME}")])
            .env(ROOT, &root)
            .env("TEMP", &temporary)
            .env("TMP", &temporary)
            .current_dir(&root)
            .spawn()
            .unwrap();
        let until = |what: &str, done: &mut dyn FnMut() -> bool| {
            let end = std::time::Instant::now() + Duration::from_secs(60);
            while !done() {
                assert!(std::time::Instant::now() < end, "timed out: {what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        until("the last window", &mut || root.join("window").exists());
        assert_eq!(fs::read_to_string(root.join("window")).unwrap(), "[]");
        assert!(!root.join("Programs/Bareed").exists());
        std::thread::sleep(Duration::from_millis(1000));
        assert!(launcher.try_wait().unwrap().is_none(), "ended too early");
        fs::write(root.join("close"), "").unwrap();
        assert_eq!(launcher.wait().unwrap().code(), Some(0));
        // Only the worker's own file is left, and the next one removes it.
        let digest =
            crate::update::owned_tree::sha256_regular_file(&env::current_exe().unwrap()).unwrap();
        let ended = ended_worker_name(&cfg.worker_prefix, &digest);
        let list = || -> Vec<_> {
            let entries = fs::read_dir(&temporary).unwrap();
            entries.map(|entry| entry.unwrap().file_name()).collect()
        };
        until("only the ended worker", &mut || list() == [&*ended]);
        until("an empty temp folder", &mut || {
            sweep_workers_in(&temporary, &cfg.worker_prefix);
            list().is_empty()
        });
        let left = fs::read_to_string(root.join("left")).unwrap();
        assert_eq!(left, "(None, None)");
    }

    /// The flat uninstaller runs from the temp folder itself, twice here.
    #[cfg(windows)]
    #[test]
    fn a_worker_without_a_folder_leaves_one_provable_file() {
        const WORKER: &str = "MAKTAB_TEST_FLAT_WORKER";
        const NAME: &str = "a_worker_without_a_folder_leaves_one_provable_file";
        if env::var_os(WORKER).is_some() {
            leave("DemoUninstall-", None, None);
            std::process::exit(0);
        }
        let temp = tempfile::tempdir().unwrap();
        let me = env::current_exe().unwrap();
        let digest = crate::update::owned_tree::sha256_regular_file(&me).unwrap();
        for pid in 1..=2 {
            let copy = temp.path().join(format!("Demo-uninstall-{pid}.exe"));
            fs::copy(&me, &copy).unwrap();
            let status = crate::update::command_without_console(&copy)
                .args(["--exact", &format!("update::uninstall::tests::{NAME}")])
                .env(WORKER, "1")
                .env("TEMP", temp.path())
                .env("TMP", temp.path())
                .status()
                .unwrap();
            assert!(status.success());
            let entries = fs::read_dir(temp.path()).unwrap();
            let names: Vec<_> = entries.map(|entry| entry.unwrap().file_name()).collect();
            assert_eq!(names, [&*ended_worker_name("DemoUninstall-", &digest)]);
        }
        let _ = patient(|| {
            sweep_workers_in(temp.path(), "DemoUninstall-");
            match fs::read_dir(temp.path())?.next() {
                Some(_) => Err(io::Error::from_raw_os_error(32)),
                None => Ok(()),
            }
        });
        assert!(fs::read_dir(temp.path()).unwrap().next().is_none());
    }

    #[test]
    fn only_a_file_named_after_its_content_is_swept() {
        use sha2::{Digest, Sha256};
        let temp = tempfile::tempdir().unwrap();
        let name = |prefix: &str, content: &[u8]| {
            let digest: [u8; 32] = Sha256::digest(content).into();
            temp.path().join(ended_worker_name(prefix, &digest))
        };
        let ours = name("DemoUninstall-", b"worker");
        fs::write(&ours, b"worker").unwrap();
        let kept = [
            name("DemoUninstall-", b"other content"),
            name("OtherUninstall-", b"worker"),
            temp.path().join("DemoUninstall-notes.exe"),
        ];
        for path in &kept {
            fs::write(path, b"worker").unwrap();
        }
        let folder = name("DemoUninstall-", b"folder");
        fs::create_dir(&folder).unwrap();
        sweep_workers_in(temp.path(), "DemoUninstall-");
        assert!(!ours.exists());
        assert!(folder.is_dir());
        for path in &kept {
            assert_eq!(fs::read(path).unwrap(), b"worker");
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // As if it still ran: it stays, and goes the next time.
            fs::write(&ours, b"worker").unwrap();
            let running = fs::File::options()
                .read(true)
                .share_mode(1)
                .open(&ours)
                .unwrap();
            sweep_workers_in(temp.path(), "DemoUninstall-");
            assert!(ours.exists());
            drop(running);
            sweep_workers_in(temp.path(), "DemoUninstall-");
            assert!(!ours.exists());
        }
    }

    #[test]
    fn launcher_cleanup_requires_original_file_and_digest() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("recovery.exe");
        fs::write(&path, b"worker").unwrap();
        let sha = crate::update::owned_tree::sha256_regular_file(&path).unwrap();
        let original = observe_image(&path).unwrap();
        fs::write(&path, b"changed").unwrap();
        assert!(fs_ops::remove_observed(&path, sha, &original).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"changed");
        fs::rename(&path, temp.path().join("old")).unwrap();
        fs::write(&path, b"worker").unwrap();
        assert!(fs_ops::remove_observed(&path, sha, &original).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"worker");
        fs_ops::remove_observed(&path, sha, &observe_image(&path).unwrap()).unwrap();
        assert!(!path.exists());
    }

    fn fixture(cfg: &AppUninstallConfig, dir: &Path) {
        let exe = cfg.paths.executable(dir);
        let marker = cfg.paths.marker(dir);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&exe, vec![7u8; 3000]).unwrap();
        fs::write(&marker, &cfg.version).unwrap();
        fs::write(dir.join(&cfg.uninstaller_name), vec![1u8; 5000]).unwrap();
    }

    fn fixture_manifested(cfg: &AppUninstallConfig, dir: &Path) {
        fixture(cfg, dir);
        crate::update::owned_tree::write_manifest(
            dir,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
    }

    #[test]
    fn bareed_entry_matches_settings_and_programs_and_features() {
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let dir = Path::new(r"C:\Users\someone\AppData\Local").join("Programs/Bareed/current");
        let values = cfg.entry(&dir, 2048);
        let get = |name: &str| {
            values
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        let text = |s: &str| Value::Text(s.into());
        assert_eq!(get("DisplayName"), text("Bareed"));
        assert_eq!(get("DisplayVersion"), text("0.6.57"));
        assert_eq!(get("Publisher"), text("Hamza Labs"));
        assert_eq!(
            get("DisplayIcon"),
            text(r"C:\Users\someone\AppData\Local\Programs\Bareed\current\Bareed.exe,0")
        );
        assert_eq!(
            get("InstallLocation"),
            text(r"C:\Users\someone\AppData\Local\Programs\Bareed")
        );
        assert_eq!(get("EstimatedSize"), Value::Number(2048));
        assert_eq!(
            get("UninstallString"),
            text(r#""C:\Users\someone\AppData\Local\Programs\Bareed\current\BareedUninstall.exe""#)
        );
        assert_eq!(
            get("QuietUninstallString"),
            text(
                r#""C:\Users\someone\AppData\Local\Programs\Bareed\current\BareedUninstall.exe" --quiet"#
            )
        );
    }

    #[test]
    fn test_parent_accepts_only_throwaway_keys() {
        assert_eq!(
            test_parent(r"HKCU\Software\BareedTest-1f2e").as_deref(),
            Some(r"Software\BareedTest-1f2e\Uninstall")
        );
        assert_eq!(
            test_parent(r"HKCU\Software\MaktabTest-abc9\").as_deref(),
            Some(r"Software\MaktabTest-abc9\Uninstall")
        );
        for wrong in [
            "",
            r"Software\Microsoft\Windows\CurrentVersion",
            r"Software\BareedTest-",
            r"Software\MaktabTest-x\..\Microsoft",
            r"HKLM\Software\BareedTest-1",
        ] {
            assert_eq!(test_parent(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn program_files_selects_only_managed_entries() {
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        for dir in [
            "current",
            ".bareed-previous",
            ".bareed-stage-aB3dE9",
            "providers",
        ] {
            fixture(&cfg, &base.join(dir));
        }
        for file in [
            ".bareed-quit",
            ".bareed-update-failed",
            ".bareed-install.lock",
            "notes.txt",
        ] {
            fs::write(base.join(file), b"x").unwrap();
        }
        fs::create_dir(base.join("Other")).unwrap();
        let names: Vec<_> = program_files(&cfg, base)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                ".bareed-previous",
                ".bareed-quit",
                ".bareed-stage-aB3dE9",
                ".bareed-update-failed",
                "current",
                "providers",
            ]
        );
    }

    #[test]
    fn review_keep_unowned_files() {
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let dir = base.join("current");
        let profile = temp.path().join("Profile/Desktop");
        fixture_manifested(&cfg, &dir);
        fs::create_dir_all(profile.join("updates")).unwrap();
        fs::write(profile.join("vault"), b"secret").unwrap();
        fs::write(profile.join("updates/BareedSetup-partial.exe"), b"old").unwrap();
        fs::write(profile.join("updates/release-watermark"), b"wm").unwrap();
        let menu = temp.path().join("menu");
        fs::create_dir(&menu).unwrap();
        fs::write(menu.join("Bareed.lnk"), b"other application").unwrap();
        fs::write(base.join("providers"), b"user list").unwrap();
        fs::write(profile.join("updates/BareedSetup-notes.txt"), b"user notes").unwrap();
        let plan = Plan {
            config: cfg,
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: Some(menu.clone()),
            profile: profile.clone(),
            packages: None,
            worker: temp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            !done
                .kept
                .contains(&profile.join("updates/BareedSetup-partial.exe"))
        );
        assert!(!dir.exists());
        assert_eq!(
            (
                base.join("providers").exists(),
                profile.join("updates/BareedSetup-notes.txt").exists(),
                menu.join("Bareed.lnk").exists()
            ),
            (true, true, true)
        );
        assert!(profile.join("vault").is_file());
        assert!(profile.join("updates/BareedSetup-partial.exe").exists());
        assert!(profile.join("updates/release-watermark").is_file());
    }

    #[test]
    fn run_removes_app_and_leaves_data_unless_requested() {
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let dir = base.join("current");
        let profile = temp.path().join("Profile/Desktop");
        fixture_manifested(&cfg, &dir);
        fs::create_dir_all(profile.join("updates")).unwrap();
        fs::write(profile.join("vault"), b"secret").unwrap();
        fs::write(profile.join("updates/BareedSetup-partial.exe"), b"old").unwrap();
        fs::write(profile.join("updates/release-watermark"), b"wm").unwrap();
        let plan = Plan {
            config: cfg,
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: profile.clone(),
            packages: None,
            worker: temp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            !done
                .kept
                .contains(&profile.join("updates/BareedSetup-partial.exe"))
        );
        assert!(!dir.exists());
        assert!(profile.join("vault").is_file());
        assert!(profile.join("updates/BareedSetup-partial.exe").exists());
        assert!(profile.join("updates/release-watermark").is_file());
    }

    #[test]
    fn park_prefers_user_owned_folder_on_same_drive_and_enforces_allowed_bounds() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let dir = base.join("current");
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("BareedUninstall.exe");
        fs::write(&exe, b"img").unwrap();
        let missing_worker = temp.path().join("missing-worker");
        let docs = temp.path().join("Documents");
        fs::create_dir(&docs).unwrap();
        // `base` itself and `base.parent()` (`Programs`) are excluded by `allowed`,
        // while `docs` is an allowed user-owned folder on the same drive.
        // Force `base.parent()` (`Programs`) not to be used by removing write or
        // testing directly when `base` is symlinked / on its own subtree:
        // verify `park` succeeds and places the parked image outside `base`.
        let parked = park(
            &exe,
            "BareedUninstall-",
            &missing_worker,
            &[base.clone(), docs.clone()],
        )
        .unwrap();
        assert!(parked.is_file());
        assert!(!parked.starts_with(&base));
        let _ = fs::remove_file(&parked);
        unpark(&parked, &missing_worker);
    }

    #[cfg(windows)]
    struct Running(std::process::Child);
    #[cfg(windows)]
    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(windows)]
    struct Sandbox {
        plan: Plan,
        parent: String,
        _reg: registry::MemoryRegistryGuard,
        temp: tempfile::TempDir,
    }

    #[cfg(windows)]
    impl Sandbox {
        fn new() -> Sandbox {
            let reg = registry::use_memory_registry();
            let temp = tempfile::tempdir().unwrap();
            let parent = format!(r"Software\MaktabTest-{}\Uninstall", random_token());
            let cfg = AppUninstallConfig::bareed("0.6.57");
            let dir = temp.path().join("Local/Programs/Bareed/current");
            fixture(&cfg, &dir);
            fs::write(dir.join("README.md"), b"read me").unwrap();
            crate::update::owned_tree::write_manifest(
                &dir,
                crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
            )
            .unwrap();
            let worker = temp.path().join("worker");
            fs::create_dir(&worker).unwrap();
            let plan = Plan {
                config: cfg,
                scope: Scope {
                    registry: Some(parent.clone()),
                    ..Scope::isolated()
                },
                start_menu: None,
                profile: temp.path().join("Local/Bareed/Desktop"),
                packages: None,
                worker,
                delete_data: false,
                say: english,
                dir,
            };
            register(&plan.config, &plan.dir, &plan.scope).unwrap();
            Sandbox {
                plan,
                parent,
                _reg: reg,
                temp,
            }
        }
        fn run(&self) -> Result<Done, String> {
            run(
                &self.plan,
                &AtomicBool::new(false),
                Some(Duration::from_secs(5)),
                |_, _| {},
            )
        }
        fn gone(&self) -> bool {
            let lock_name = self
                .plan
                .config
                .paths
                .lock_path(&self.plan.dir)
                .file_name()
                .map(|n| n.to_os_string());
            let parent = self.plan.dir.parent().unwrap();
            let only_permanent_lock = fs::read_dir(parent)
                .map(|rd| rd.flatten().all(|e| Some(e.file_name()) == lock_name))
                .unwrap_or(true);
            registry::read(
                &self.parent,
                &self.plan.config.registry_key,
                "UninstallString",
            )
            .is_none()
                && !self.plan.dir.exists()
                && only_permanent_lock
        }
        fn can_retry(&self) -> bool {
            let exe = self.plan.dir.join(&self.plan.config.uninstaller_name);
            registry::read(
                &self.parent,
                &self.plan.config.registry_key,
                "UninstallString",
            ) == Some(Value::Text(format!("\"{}\"", windows_path(&exe))))
                && fs::read(exe).is_ok_and(|b| !b.is_empty())
        }
        fn start_uninstaller(&self) -> Running {
            let exe = self.plan.dir.join(&self.plan.config.uninstaller_name);
            fs::copy(system_folder().unwrap().join("cmd.exe"), &exe).unwrap();
            let manifest_path = self
                .plan
                .dir
                .join(crate::update::owned_tree::INSTALL_MANIFEST);
            if manifest_path.is_file() {
                let sha = crate::update::owned_tree::sha256_regular_file(&exe).unwrap();
                let mut hex = String::with_capacity(64);
                for b in sha {
                    use std::fmt::Write;
                    let _ = write!(&mut hex, "{b:02x}");
                }
                let key = self.plan.config.uninstaller_name.to_ascii_lowercase();
                let old = fs::read_to_string(&manifest_path).unwrap();
                let mut updated: String = old
                    .lines()
                    .map(|line| {
                        if let Some((_, rel)) = line.split_once(' ')
                            && rel.eq_ignore_ascii_case(&key)
                        {
                            format!("{hex} {rel}")
                        } else {
                            line.to_owned()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                updated.push('\n');
                fs::write(&manifest_path, updated).unwrap();
            }
            Running(
                crate::update::command_without_console(windows_path(&exe))
                    .arg("/d")
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap(),
            )
        }
    }

    #[cfg(windows)]
    fn hold(path: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        fs::File::options()
            .read(true)
            .share_mode(0)
            .open(path)
            .unwrap()
    }

    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        assert!(
            crate::update::command_without_console(system_folder().unwrap().join("cmd.exe"))
                .args(["/d", "/c", "mklink", "/J"])
                .args([windows_path(link), windows_path(target)])
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn deleting_data_follows_no_link() {
        let tmp = tempfile::tempdir().unwrap();
        let (data, outside) = (tmp.path().join("Demo"), tmp.path().join("outside"));
        fs::create_dir_all(data.join("recovery/empty")).unwrap();
        fs::write(data.join("recovery/1.docx"), b"unsaved").unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("mine.txt"), b"mine").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, data.join("recovery/link")).unwrap();
        #[cfg(windows)]
        junction(&data.join("recovery/link"), &outside);

        let told = delete_data_folder(&data);
        assert!(told.left.is_empty(), "{told:?}");
        assert!(!data.exists());
        assert_eq!(told.kept.len(), 1);
        assert!(told.kept[0].ends_with("outside"), "{told:?}");
        assert_eq!(fs::read(outside.join("mine.txt")).unwrap(), b"mine");

        // Nothing there: nothing to do, and nothing to tell.
        let told = delete_data_folder(&data);
        assert!(told.kept.is_empty() && told.left.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn deleting_data_goes_on_past_a_file_in_use() {
        let tmp = tempfile::tempdir().unwrap();
        let (data, outside) = (tmp.path().join("Demo"), tmp.path().join("outside"));
        for folder in ["a", "b", "c"] {
            fs::create_dir_all(data.join(folder)).unwrap();
            fs::write(data.join(folder).join("1.txt"), b"1").unwrap();
            fs::write(data.join(folder).join("2.txt"), b"2").unwrap();
        }
        fs::create_dir(&outside).unwrap();
        junction(&data.join("a/link"), &outside);
        junction(&data.join("c/link"), &outside);
        let held = hold(&data.join("b/1.txt"));

        let told = delete_data_folder(&data);
        // Only the file is listed, not the folders it is in, and what the
        // links led to is still told.
        let left: Vec<_> = told.left.iter().map(|(path, _)| path).collect();
        assert_eq!(left, [&data.join("b/1.txt")]);
        assert_eq!(told.kept.len(), 2, "{told:?}");
        assert!(!data.join("a").exists() && !data.join("c").exists());
        assert!(!data.join("b/2.txt").exists() && outside.exists());
        drop(held);
        assert_eq!(fs::read(data.join("b/1.txt")).unwrap(), b"1");
        assert!(delete_data_folder(&data).left.is_empty());
        assert!(!data.exists());
    }

    #[cfg(windows)]
    #[test]
    fn deleting_data_takes_read_only_files_and_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("Demo");
        fs::create_dir_all(data.join("folder")).unwrap();
        fs::write(data.join("folder/1.txt"), b"1").unwrap();
        fs::write(data.join("held.txt"), b"2").unwrap();
        let read_only = |path: &Path| {
            let mut now = fs::metadata(path).unwrap().permissions();
            now.set_readonly(true);
            fs::set_permissions(path, now).unwrap();
        };
        // The same file has another name outside the folder.
        let outside = tmp.path().join("outside.txt");
        fs::hard_link(data.join("folder/1.txt"), &outside).unwrap();
        for path in ["folder/1.txt", "folder", "held.txt"] {
            read_only(&data.join(path));
        }
        let held = hold(&data.join("held.txt"));
        let told = delete_data_folder(&data);
        assert_eq!(told.left.len(), 1, "{told:?}");
        assert!(!data.join("folder").exists());
        assert_eq!(fs::read(&outside).unwrap(), b"1");
        let mut now = fs::metadata(&outside).unwrap().permissions();
        assert!(now.readonly(), "the outside name is as it was");
        #[allow(clippy::permissions_set_readonly_false)] // Only Windows.
        now.set_readonly(false);
        fs::set_permissions(&outside, now).unwrap();
        drop(held);
        // What stays is as it was.
        let now = fs::metadata(data.join("held.txt")).unwrap();
        assert!(now.permissions().readonly());
        assert!(delete_data_folder(&data).left.is_empty());
        assert!(!data.exists());
    }

    /// Such as a file that is only in the cloud: it is deleted, so it is not
    /// told as kept.
    #[cfg(windows)]
    #[test]
    fn deleting_data_does_not_take_every_reparse_point_for_a_link() {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn DeviceIoControl(
                file: *mut std::ffi::c_void,
                code: u32,
                input: *const std::ffi::c_void,
                input_len: u32,
                output: *mut std::ffi::c_void,
                output_len: u32,
                returned: *mut u32,
                overlapped: *mut std::ffi::c_void,
            ) -> i32;
        }
        const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00a4;
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("Demo");
        fs::create_dir(&data).unwrap();
        let path = data.join("cloud.txt");
        fs::write(&path, b"cloud").unwrap();
        // REPARSE_GUID_DATA_BUFFER: a tag that is not Microsoft's and does
        // not stand for another name, the length of the data, a GUID, data.
        let mut buffer = Vec::new();
        buffer.extend(0x0000_0099_u32.to_le_bytes());
        buffer.extend(4_u16.to_le_bytes());
        buffer.extend(0_u16.to_le_bytes());
        buffer.extend([7_u8; 16]);
        buffer.extend([1_u8; 4]);
        let file = fs::File::options()
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(&path)
            .unwrap();
        let mut returned = 0;
        // SAFETY: the handle and the buffer outlive this synchronous call.
        let set = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_SET_REPARSE_POINT,
                buffer.as_ptr().cast(),
                buffer.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(set, 0, "{}", io::Error::last_os_error());
        drop(file);
        let meta = fs::symlink_metadata(&path).unwrap();
        assert!(crate::update::owned_tree::is_symlink_or_reparse(&meta));

        let told = delete_data_folder(&data);
        assert!(told.kept.is_empty() && told.left.is_empty(), "{told:?}");
        assert!(!data.exists());
    }

    #[cfg(windows)]
    fn mail(folder: &Path) {
        fs::create_dir_all(folder.join("mail.rocks")).unwrap();
        fs::write(folder.join("mail.rocks/1.sst"), b"mail").unwrap();
        fs::write(folder.join("vault"), b"key").unwrap();
        fs::write(folder.join("theme.txt"), b"Dark").unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn deferred_cleanup_never_deletes_an_unknown_worker_sibling() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("worker-1");
        fs::create_dir(&folder).unwrap();
        let foreign = folder.join("mine.pdf");
        fs::write(&foreign, b"mine").unwrap();
        leave("worker-", Some(&folder.join("app.exe")), None);
        assert_eq!(fs::read(foreign).unwrap(), b"mine");
    }

    #[cfg(windows)]
    #[test]
    fn finishes_when_the_worker_folder_cannot_take_the_uninstaller() {
        let mut sandbox = Sandbox::new();
        sandbox.plan.worker = sandbox.temp.path().join("missing");
        let running = sandbox.start_uninstaller();
        let done = sandbox.run().unwrap();
        assert!(sandbox.gone());
        let parked = done.parked.unwrap();
        let folder = parked.parent().unwrap();
        assert_eq!(
            folder.parent().unwrap(),
            sandbox.temp.path().join("Local/Programs")
        );
        let name = folder.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(&sandbox.plan.config.worker_prefix));
        assert!(done.kept.contains(&parked));
        drop(running);
        assert!(parked.exists());
    }

    #[cfg(windows)]
    fn second_drive_root() -> PathBuf {
        let drive = |p: &Path| {
            p.canonicalize()
                .unwrap()
                .components()
                .next()
                .unwrap()
                .as_os_str()
                .to_ascii_lowercase()
        };
        let candidate = env::var_os("MAKTAB_SECOND_DRIVE_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| env::current_exe().unwrap().parent().unwrap().to_owned());
        fs::create_dir_all(&candidate).unwrap();
        assert_ne!(
            drive(&candidate),
            drive(&env::temp_dir()),
            "X11: two-drive test requires a distinct second volume (set MAKTAB_SECOND_DRIVE_ROOT)"
        );
        candidate
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a second drive (set MAKTAB_SECOND_DRIVE_ROOT and run with --ignored)"]
    fn finishes_when_the_install_is_a_link_to_another_drive() {
        let other_root = second_drive_root();
        for own in [true, false] {
            link_to_another_drive(&other_root, own);
            link_to_another_drive_keeps_user_file(&other_root, own);
        }
    }

    #[cfg(windows)]
    fn link_to_another_drive(build: &Path, own: bool) {
        let other = tempfile::tempdir_in(build).unwrap();
        let mut sandbox = Sandbox::new();
        let documents = other.path().join("Documents");
        if own {
            fs::create_dir(&documents).unwrap();
            sandbox.plan.scope.own = vec![
                env::temp_dir(),
                other.path().join("Apps/Bareed"),
                documents.clone(),
            ];
        }
        let base = sandbox.plan.dir.parent().unwrap();
        let moved = other.path().join("Apps/Bareed");
        fs::create_dir(other.path().join("Apps")).unwrap();
        fs::rename(base, &moved)
            .or_else(|_| {
                fixture(&sandbox.plan.config, &moved.join("current"));
                fs::remove_dir_all(base)
            })
            .unwrap();
        // Register the shipped README.md in the fixture's installed manifest,
        // matching what real setup installs write.
        fs::write(moved.join("current/README.md"), b"read me").unwrap();
        crate::update::owned_tree::write_manifest(
            &moved.join("current"),
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        junction(base, &moved);
        assert!(sandbox.run().unwrap_err().contains("link"));
        assert!(moved.join("current/Bareed.exe").is_file());
        assert!(moved.join("current/BareedUninstall.exe").is_file());
        assert_eq!(
            fs::read(moved.join("current/README.md")).unwrap(),
            b"read me"
        );
        assert!(
            !sandbox
                .plan
                .config
                .paths
                .lock_path(&moved.join("current"))
                .exists()
        );
        // Exercise a real two-volume removal via the direct path only.
        fs::remove_dir(base).unwrap();
        sandbox.plan.dir = moved.join("current");
        register(&sandbox.plan.config, &sandbox.plan.dir, &sandbox.plan.scope).unwrap();
        let running = sandbox.start_uninstaller();
        let done = sandbox.run().unwrap();
        let parked = done.parked.unwrap();
        let folder = parked.parent().unwrap().to_owned();
        let place = other.path().join("Apps");
        assert!(
            same_path(folder.parent().unwrap(), &place, true),
            "{parked:?}"
        );
        assert!(sandbox.gone() && !moved.join("current").exists());
        drop(running);
        assert!(done.kept.contains(&parked));
        assert!(parked.exists());
    }

    #[cfg(windows)]
    fn link_to_another_drive_keeps_user_file(build: &Path, own: bool) {
        let other = tempfile::tempdir_in(build).unwrap();
        let mut sandbox = Sandbox::new();
        let documents = other.path().join("Documents");
        if own {
            fs::create_dir(&documents).unwrap();
            sandbox.plan.scope.own = vec![
                env::temp_dir(),
                other.path().join("Apps/Bareed"),
                documents.clone(),
            ];
        }
        let base = sandbox.plan.dir.parent().unwrap();
        let moved = other.path().join("Apps/Bareed");
        fs::create_dir(other.path().join("Apps")).unwrap();
        fixture(&sandbox.plan.config, &moved.join("current"));
        fs::write(moved.join("current/README.md"), b"read me").unwrap();
        crate::update::owned_tree::write_manifest(
            &moved.join("current"),
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        // Add a user-created file NOT in the manifest: must be kept through the
        // cross-drive link and named to the user.
        let user_file = moved.join("current/user-notes.txt");
        fs::write(&user_file, b"keep-my-notes-across-link").unwrap();
        fs::remove_dir_all(base).unwrap();
        junction(base, &moved);

        assert!(sandbox.run().unwrap_err().contains("link"));
        assert!(moved.join("current/Bareed.exe").is_file());
        assert!(moved.join("current/BareedUninstall.exe").is_file());
        assert_eq!(
            fs::read(moved.join("current/README.md")).unwrap(),
            b"read me"
        );
        assert!(
            !sandbox
                .plan
                .config
                .paths
                .lock_path(&moved.join("current"))
                .exists()
        );
        // Exercise a real two-volume removal via the direct path only.
        fs::remove_dir(base).unwrap();
        sandbox.plan.dir = moved.join("current");
        register(&sandbox.plan.config, &sandbox.plan.dir, &sandbox.plan.scope).unwrap();
        let running = sandbox.start_uninstaller();
        let done = sandbox.run().unwrap();
        assert!(!moved.join("current/Bareed.exe").exists());
        assert!(!moved.join("current/README.md").exists());
        assert_eq!(
            fs::read(&user_file).unwrap(),
            b"keep-my-notes-across-link",
            "own={own}: user file must be kept untouched through the cross-drive link"
        );
        assert!(
            done.kept.iter().any(|p| p.ends_with("user-notes.txt")),
            "own={own}: kept user file must be reported in done.kept: {:?}",
            done.kept
        );
        assert!(
            done.problems.iter().any(|p| p.contains("user-notes.txt")),
            "own={own}: kept user file must be named in done.problems: {:?}",
            done.problems
        );
        drop(running);
        if let Some(parked) = done.parked {
            assert!(done.kept.contains(&parked));
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a second drive (set MAKTAB_SECOND_DRIVE_ROOT and run with --ignored)"]
    fn finishes_when_temp_is_on_another_drive() {
        let other_root = second_drive_root();
        let other = tempfile::tempdir_in(other_root).unwrap();
        let mut sandbox = Sandbox::new();
        sandbox.plan.worker = other.path().to_owned();
        let probe = sandbox.temp.path().join("probe");
        fs::write(&probe, b"x").unwrap();
        assert_eq!(
            fs::rename(&probe, other.path().join("probe"))
                .unwrap_err()
                .raw_os_error(),
            Some(17)
        );
        let running = sandbox.start_uninstaller();
        let done = sandbox.run().unwrap();
        assert!(sandbox.gone() && done.parked.unwrap().is_file());
        drop(running);
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_file_keeps_the_entry_and_its_uninstaller() {
        for locked in ["README.md", "Bareed.exe", "BareedUninstall.exe"] {
            let mut sandbox = Sandbox::new();
            let tick = locked != "BareedUninstall.exe";
            mail(&sandbox.plan.profile);
            sandbox.plan.delete_data = tick;
            let held = hold(&sandbox.plan.dir.join(locked));
            let error = sandbox.run().unwrap_err();
            assert!(
                error.contains(locked) && error.contains("another program is using it"),
                "{error}"
            );
            drop(held);
            assert!(sandbox.can_retry(), "{locked}");
            if tick {
                sandbox
                    .plan
                    .config
                    .paths
                    .managed_version(&sandbox.plan.dir)
                    .unwrap();
            }
            assert!(
                sandbox.plan.profile.join("mail.rocks/1.sst").is_file(),
                "{locked}"
            );
            let _running = sandbox.start_uninstaller();
            sandbox.run().unwrap();
            assert!(sandbox.gone(), "{locked}");
            assert_eq!(sandbox.plan.profile.exists(), !tick);
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_linked_profile_goes_only_when_it_is_all_bareeds() {
        // Unified rule: NEVER traverse a linked profile folder for update
        // leftovers OR for "Delete my data". When delete_data=true, remove
        // ONLY the link itself and report where the linked data still is.
        let mut sandbox = Sandbox::new();
        let moved = sandbox.temp.path().join("moved");
        mail(&moved);
        fs::create_dir_all(sandbox.plan.profile.parent().unwrap()).unwrap();
        junction(&sandbox.plan.profile, &moved);
        sandbox.run().unwrap();
        assert!(moved.join("mail.rocks/1.sst").is_file() && sandbox.plan.profile.is_symlink());
        sandbox.plan.delete_data = true;
        let done = sandbox.run().unwrap();
        assert_eq!(done.kept, [moved.canonicalize().unwrap()]);
        assert!(!shown(&done.kept[0]).starts_with(r"\\?"));
        assert!(
            moved.join("mail.rocks/1.sst").is_file(),
            "linked profile target must never be deleted"
        );
        assert!(
            fs::symlink_metadata(&sandbox.plan.profile).is_err(),
            "only the link itself is removed when delete_data=true"
        );
        assert!(!sandbox.temp.path().join("Local/Bareed").exists());

        for stranger in [true, false] {
            let mut sandbox = Sandbox::new();
            let shared = sandbox.temp.path().join("shared");
            if stranger {
                mail(&shared);
                fs::write(shared.join("taxes.xlsx"), b"mine").unwrap();
            } else {
                fs::create_dir_all(shared.join("Print")).unwrap();
            }
            let before = fs::read_dir(&shared).unwrap().count();
            fs::create_dir_all(sandbox.plan.profile.parent().unwrap()).unwrap();
            junction(&sandbox.plan.profile, &shared);
            sandbox.plan.delete_data = true;
            let done = sandbox.run().unwrap();
            assert_eq!(done.kept, [shared.canonicalize().unwrap()]);
            assert!(!shown(&done.kept[0]).starts_with(r"\\?"));
            assert_eq!(fs::read_dir(&shared).unwrap().count(), before);
            assert!(fs::symlink_metadata(&sandbox.plan.profile).is_err() && sandbox.gone());
        }
    }

    #[cfg(windows)]
    #[test]
    fn links_inside_or_above_the_profile_are_never_followed() {
        // Case 1: Junction ABOVE `profile` (`Local/Bareed` -> `root`).
        // Never traverse `Local/Bareed` for updates OR for delete_data; with
        // delete_data=true, remove only the junction itself and report `root`.
        let mut sandbox = Sandbox::new();
        let (outside, deep) = (
            sandbox.temp.path().join("outside"),
            sandbox.temp.path().join("deep"),
        );
        for folder in [&outside, &deep] {
            fs::create_dir(folder).unwrap();
            fs::write(folder.join("keep.txt"), b"mine").unwrap();
        }
        fs::write(outside.join("BareedSetup-partial.exe"), b"mine").unwrap();
        let root = sandbox.temp.path().join("root");
        mail(&root.join("Desktop"));
        fs::write(root.join("keep.txt"), b"mine").unwrap();
        junction(sandbox.plan.profile.parent().unwrap(), &root);
        junction(&sandbox.plan.profile.join("updates"), &outside);
        junction(&sandbox.plan.profile.join("mail.rocks/link"), &deep);
        sandbox.run().unwrap();
        assert!(sandbox.plan.profile.join("updates").is_symlink());
        assert!(outside.join("BareedSetup-partial.exe").is_file());
        sandbox.plan.delete_data = true;
        assert_eq!(sandbox.run().unwrap().kept, [root.canonicalize().unwrap()]);
        assert!(
            fs::symlink_metadata(sandbox.plan.profile.parent().unwrap()).is_err(),
            "ancestor junction itself is removed when delete_data=true"
        );
        assert!(
            root.join("Desktop/mail.rocks/1.sst").is_file() && root.join("keep.txt").is_file(),
            "target of ancestor junction must remain completely untouched"
        );
        assert!(
            outside.join("keep.txt").is_file() && outside.join("BareedSetup-partial.exe").is_file()
        );
        assert!(deep.join("keep.txt").is_file());

        // Case 2: Plain `Local/Bareed/Desktop` with junctions INSIDE it (`updates` and `mail.rocks/link`).
        // Neither junction is followed; both links are removed and both targets are reported.
        let mut sandbox2 = Sandbox::new();
        let outside2 = sandbox2.temp.path().join("outside2");
        let deep2 = sandbox2.temp.path().join("deep2");
        for folder in [&outside2, &deep2] {
            fs::create_dir(folder).unwrap();
            fs::write(folder.join("keep.txt"), b"mine").unwrap();
        }
        fs::write(outside2.join("BareedSetup-partial.exe"), b"mine").unwrap();
        mail(&sandbox2.plan.profile);
        junction(&sandbox2.plan.profile.join("updates"), &outside2);
        junction(&sandbox2.plan.profile.join("mail.rocks/link"), &deep2);
        sandbox2.run().unwrap();
        assert!(outside2.join("BareedSetup-partial.exe").is_file());
        sandbox2.plan.delete_data = true;
        let done2 = sandbox2.run().unwrap();
        let mut want = vec![
            outside2.canonicalize().unwrap(),
            deep2.canonicalize().unwrap(),
        ];
        want.sort();
        assert_eq!(done2.kept, want);
        assert!(!sandbox2.plan.profile.exists());
        assert!(outside2.join("keep.txt").is_file());
        assert!(deep2.join("keep.txt").is_file());
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_mail_file_keeps_the_entry_too() {
        let mut sandbox = Sandbox::new();
        mail(&sandbox.plan.profile);
        sandbox.plan.delete_data = true;
        let held = hold(&sandbox.plan.profile.join("mail.rocks/1.sst"));
        assert!(sandbox.run().is_err());
        assert!(sandbox.can_retry());
        drop(held);
        sandbox.run().unwrap();
        assert!(sandbox.gone() && !sandbox.temp.path().join("Local/Bareed").exists());
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_that_stays_puts_the_uninstaller_back() {
        for missing_worker in [false, true] {
            let mut sandbox = Sandbox::new();
            if missing_worker {
                sandbox.plan.worker = sandbox.temp.path().join("missing");
            }
            let inside = {
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::{
                    FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE,
                };
                fs::File::options()
                    .read(true)
                    .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                    .open(&sandbox.plan.dir)
                    .unwrap()
            };
            assert!(sandbox.run().is_err());
            assert!(sandbox.can_retry());
            let programs = sandbox.temp.path().join("Local/Programs");
            assert_eq!(
                fs::read_dir(programs).unwrap().count(),
                1,
                "a parking folder was left"
            );
            drop(inside);
            sandbox.run().unwrap();
            assert!(sandbox.gone());
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_running_bareed_keeps_its_files_until_it_closes() {
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("Programs/Bareed/current");
        fixture_manifested(&cfg, &dir);
        let running = cfg.paths.lock(&dir).unwrap();
        running.lock_shared().unwrap();
        let plan = Plan {
            config: cfg.clone(),
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("profile"),
            packages: None,
            worker: env::temp_dir(),
            delete_data: false,
            say: english,
        };
        let error = run(
            &plan,
            &AtomicBool::new(false),
            Some(Duration::from_millis(400)),
            |_, _| {},
        )
        .unwrap_err();
        assert_eq!(error, "Timed out waiting for Bareed to close.");
        assert!(cfg.paths.executable(&dir).is_file());
        drop(running);
        run(
            &plan,
            &AtomicBool::new(false),
            Some(Duration::from_secs(5)),
            |_, _| {},
        )
        .unwrap();
        assert!(!dir.exists());
    }

    #[cfg(windows)]
    #[test]
    fn errors_without_a_windows_code_are_worded_too() {
        let mut plan = Sandbox::new().plan;
        let library = io::Error::other("failed to create temporary directory at C:\\x");
        assert_eq!(plan.reason(&library), library.to_string());
        let denied = io::Error::new(io::ErrorKind::PermissionDenied, "at C:\\x");
        assert_eq!(plan.reason(&denied), "access was denied");
        plan.say = |text, arg| {
            let arabic = [
                ("Windows could not finish this step.", "عربي"),
                ("access was denied", "مرفوض"),
            ];
            arabic
                .iter()
                .find(|(e, _)| *e == text)
                .map_or(text.replace("{0}", arg), |(_, a)| (*a).to_owned())
        };
        assert_eq!(plan.reason(&library), "عربي");
        assert_eq!(plan.reason(&denied), "مرفوض");
    }

    #[cfg(windows)]
    #[test]
    fn a_container_that_is_not_there_counts_as_deleted_and_registry_round_trips() {
        let _reg = registry::use_memory_registry();
        let missing = format!("hamzalabs.maktab.missing.{}", random_token());
        assert!(delete_container(&missing).is_ok());

        let parent = format!(r"Software\MaktabTest-{}\Uninstall", random_token());
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let dir = Path::new(r"C:\Users\someone\AppData\Local\Programs\Bareed\current");
        let scope = Scope {
            registry: Some(parent.clone()),
            ..Scope::isolated()
        };
        register(&cfg, dir, &scope).unwrap();
        assert_eq!(
            registry::read(&parent, &cfg.registry_key, "DisplayName"),
            Some(Value::Text("Bareed".into()))
        );
        registry::delete(&parent, &cfg.registry_key).unwrap();
        assert_eq!(
            registry::read(&parent, &cfg.registry_key, "DisplayName"),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn x3_refuses_when_current_itself_is_a_junction_without_parking_or_deleting() {
        let sandbox = Sandbox::new();
        let victim = sandbox.temp.path().join("victim");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("BareedUninstall.exe"), b"decoy-uninstaller").unwrap();
        fs::write(victim.join("keep.txt"), b"precious").unwrap();
        fs::remove_dir_all(&sandbox.plan.dir).unwrap();
        junction(&sandbox.plan.dir, &victim);

        let err = sandbox.run().unwrap_err();
        assert!(
            err.to_lowercase().contains("link") || err.to_lowercase().contains("refus"),
            "X3: expected refusal when current is a junction, got: {err}"
        );
        assert!(
            victim.join("BareedUninstall.exe").is_file(),
            "X3: finish must never park through a junctioned current"
        );
        assert!(
            victim.join("keep.txt").is_file(),
            "X3: must never delete inside a junctioned current"
        );
    }

    #[test]
    fn x3_keeps_unknown_files_in_current_and_stage_and_reports_them() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let current = base.join("current");
        let cfg = AppUninstallConfig::bareed("0.6.57");
        fs::create_dir_all(&current).unwrap();
        let exe = cfg.paths.executable(&current);
        if let Some(parent) = exe.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&exe, b"exe").unwrap();
        let marker = cfg.paths.marker(&current);
        if let Some(parent) = marker.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&marker, "0.6.57").unwrap();
        fs::write(current.join("README.md"), b"readme").unwrap();
        crate::update::owned_tree::write_manifest(
            &current,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        fs::write(current.join("archive.db"), b"user-db").unwrap();

        // Unknown non-6-char stage folder name must not be touched at all.
        let personal_stage = base.join(".bareed-stage-personal-data");
        fs::create_dir_all(&personal_stage).unwrap();
        fs::write(personal_stage.join("notes.txt"), b"keep").unwrap();

        // Valid 6-char stage folder containing an unknown file must keep the unknown file.
        let real_stage = base.join(".bareed-stage-Ab12Cd");
        fs::create_dir_all(&real_stage).unwrap();
        fs::write(real_stage.join("user-extra.db"), b"keep-stage").unwrap();

        let plan = Plan {
            config: cfg,
            dir: current.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("profile"),
            packages: None,
            worker: temp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(!exe.exists());
        assert!(!current.join("README.md").exists());
        assert_eq!(
            fs::read(current.join("archive.db")).unwrap(),
            b"user-db",
            "X3: unknown file archive.db in current must be preserved"
        );
        assert_eq!(
            fs::read(personal_stage.join("notes.txt")).unwrap(),
            b"keep",
            "X3: .bareed-stage-personal-data must not be selected by program_files"
        );
        assert_eq!(
            fs::read(real_stage.join("user-extra.db")).unwrap(),
            b"keep-stage",
            "X3: unknown file inside .bareed-stage-Ab12Cd must be preserved"
        );
        assert!(
            done.kept.iter().any(|p| p.ends_with("archive.db")),
            "X3: kept unknown files must be reported in done.kept: {:?}",
            done.kept
        );
        assert!(
            done.problems.iter().any(|p| p.contains("archive.db")),
            "X3: kept unknown files must be reported in done.problems: {:?}",
            done.problems
        );
    }

    #[test]
    fn x3_recognizes_unix_and_bundle_executables_while_keeping_unknown_bundle_files() {
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let temp = tempfile::tempdir().unwrap();
        let app_dir = temp.path().join("current");
        let contents = app_dir.join("Contents");
        let macos = contents.join("MacOS");
        let resources = contents.join("Resources");
        fs::create_dir_all(&macos).unwrap();
        fs::create_dir_all(&resources).unwrap();
        let exe = macos.join("Bareed");
        let marker = resources.join(".bareed-version");
        fs::write(&exe, b"mach-o").unwrap();
        fs::write(&marker, "0.6.57").unwrap();

        // Pass the macOS bundle layout explicitly using relative paths so Windows CI exercises the exact same path.
        let mut policy = uninstall_tree_policy(&cfg, false);
        policy.legacy_known_paths = vec![PathBuf::from("Contents/MacOS/Bareed")];
        policy.legacy_known_hashes.push((
            "contents/macos/bareed".into(),
            super::super::owned_tree::sha256_bytes(b"mach-o"),
        ));
        policy.version_marker_paths = vec![PathBuf::from("Contents/Resources/.bareed-version")];
        let out = remove_owned_tree(&app_dir, &policy).unwrap();
        assert!(out.kept.is_empty());
        assert!(!app_dir.exists());

        fs::create_dir_all(&macos).unwrap();
        fs::create_dir_all(&resources).unwrap();
        fs::write(&exe, b"mach-o").unwrap();
        fs::write(&marker, "0.6.57").unwrap();
        let extra = contents.join("user-note.txt");
        let extra_res = resources.join("user-extra.txt");
        fs::write(&extra, b"keep").unwrap();
        fs::write(&extra_res, b"keep-res").unwrap();
        let out = remove_owned_tree(&app_dir, &policy).unwrap();
        assert!(!exe.exists());
        assert!(
            !marker.exists(),
            "our own .bareed-version marker must always be removed even when user files stay"
        );
        assert!(!macos.exists(), "empty MacOS folder should be pruned");
        assert!(
            resources.exists(),
            "Resources folder with unknown user file must stay"
        );
        let mut expected = vec![extra.clone(), extra_res.clone()];
        expected.sort();
        assert_eq!(out.kept, expected);
        assert_eq!(fs::read(&extra).unwrap(), b"keep");
        assert_eq!(fs::read(&extra_res).unwrap(), b"keep-res");
    }

    #[test]
    fn w3_flat_uninstaller_never_touches_unrelated_current_and_providers_keeps_unknown_files() {
        // Part A: Flat app under `Programs\Nosos` must NEVER select or delete `Programs\current`.
        let temp = tempfile::tempdir().unwrap();
        let programs = temp.path().join("Programs");
        let nosos_dir = programs.join("Nosos");
        let unrelated_current = programs.join("current");
        fs::create_dir_all(&nosos_dir).unwrap();
        fs::create_dir_all(&unrelated_current).unwrap();
        fs::write(nosos_dir.join("Nosos.exe"), b"nosos").unwrap();
        fs::write(unrelated_current.join("important.txt"), b"do-not-delete").unwrap();
        let flat_cfg = AppUninstallConfig {
            paths: AppPaths::new("Nosos", InstallLayout::Flat),
            version: "0.1.7".into(),
            publisher: "Hamza Labs".into(),
            url: "https://maktab.hamzalabs.dev".into(),
            registry_key: "HamzaLabs.Nosos".into(),
            uninstaller_name: "uninstall.exe".into(),
            worker_prefix: "NososUninstall-".into(),
            app_container: None,
            allowed_profile_names: Vec::new(),
            allowed_profile_tmp_prefix: None,
            extra_program_entries: Vec::new(),
            known_app_files: vec!["Nosos.exe".into(), "uninstall.exe".into()],
            legacy_doc_hashes: Vec::new(),
        };
        let selected = program_files(&flat_cfg, &programs);
        assert!(
            !selected.iter().any(|p| p == &unrelated_current),
            "W3: flat program_files must never select unrelated Programs/current: {selected:?}"
        );
        let flat_plan = Plan {
            config: flat_cfg,
            dir: nosos_dir.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("nosos-profile"),
            packages: None,
            worker: temp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        run(&flat_plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(
            fs::read(unrelated_current.join("important.txt")).unwrap(),
            b"do-not-delete",
            "W3: flat uninstaller must leave unrelated Programs/current untouched"
        );

        // Part B: Versioned `providers` and `.bareed-unfinished-uninstall` must go
        // through G1 ownership checks and keep unknown files untouched.
        let btemp = tempfile::tempdir().unwrap();
        let bbase = btemp.path().join("Programs/Bareed");
        let current = bbase.join("current");
        let cfg = AppUninstallConfig::bareed("0.6.57");
        fixture(&cfg, &current);
        let providers = bbase.join("providers");
        fs::create_dir_all(&providers).unwrap();
        fs::write(providers.join("user-provider.txt"), b"keep-prov").unwrap();
        let aside = bbase.join(".bareed-unfinished-uninstall");
        fs::create_dir_all(&aside).unwrap();
        fs::write(aside.join("BareedUninstall.exe"), b"old-uninst").unwrap();
        crate::update::owned_tree::write_manifest(
            &aside,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        fs::write(aside.join("unknown.txt"), b"keep-aside").unwrap();
        let bplan = Plan {
            config: cfg,
            dir: current,
            scope: Scope::isolated(),
            start_menu: None,
            profile: btemp.path().join("profile"),
            packages: None,
            worker: btemp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        let done = run(&bplan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(
            fs::read(providers.join("user-provider.txt")).unwrap(),
            b"keep-prov",
            "W3: unknown file in providers must be kept"
        );
        assert_eq!(
            fs::read(aside.join("unknown.txt")).unwrap(),
            b"keep-aside",
            "W3: unknown file in .bareed-unfinished-uninstall must be kept"
        );
        assert!(
            !aside.join("BareedUninstall.exe").exists(),
            "known uninstaller inside unfinished-uninstall should be cleaned"
        );
        assert!(!done.kept.is_empty());
        assert!(!done.problems.is_empty());
    }

    #[test]
    fn w4_uninstall_keeps_and_reports_user_modified_manifest_file() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let current = base.join("current");
        let cfg = AppUninstallConfig::bareed("0.6.57");
        fixture(&cfg, &current);
        crate::update::owned_tree::write_manifest(
            &current,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        // User modifies a manifest-listed file after installation.
        fs::write(current.join("README.md"), b"user-edited-readme").unwrap();

        let plan = Plan {
            config: cfg,
            dir: current.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("profile"),
            packages: None,
            worker: temp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(
            fs::read(current.join("README.md")).unwrap(),
            b"user-edited-readme",
            "W4: user-modified manifest file must never be deleted"
        );
        assert!(done.kept.contains(&current.join("README.md")));
        assert!(done.problems.iter().any(|p| p.contains("README.md")));
    }

    #[test]
    fn w5_cancel_at_commit_boundary_after_close_leaves_app_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let current = base.join("current");
        let cfg = AppUninstallConfig::bareed("0.6.57");
        fixture(&cfg, &current);
        let plan = Plan {
            config: cfg.clone(),
            dir: current.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("profile"),
            packages: None,
            worker: temp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        let gate = CancelGate::new();
        let err = run_with_gate_inner(
            &plan,
            &gate,
            None,
            None,
            false,
            || {
                assert!(gate.request_cancel());
            },
            |_, _| {},
        )
        .unwrap_err();
        assert_eq!(err, UninstallError::Cancelled);
        assert!(
            cfg.paths.executable(&current).is_file(),
            "W5: cancel before begin_commit must leave executable untouched"
        );
        assert!(
            cfg.paths.marker(&current).is_file() && current.join("BareedUninstall.exe").is_file(),
            "W5: cancel before begin_commit must leave all files untouched"
        );
    }

    #[test]
    fn w6_uninstall_keeps_a_waiters_lock_and_unlocks_it() {
        #[cfg(windows)]
        const WAITING: &str = "MAKTAB_TEST_W6_WAITING_LOCK";
        #[cfg(windows)]
        if let Some(path) = std::env::var_os(WAITING) {
            let waiter = fs::File::options()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            println!("waiter ready");
            std::io::Write::flush(&mut std::io::stdout()).unwrap();
            std::io::stdin().read_line(&mut String::new()).unwrap();
            waiter.try_lock().unwrap();
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let current = base.join("current");
        let cfg = AppUninstallConfig::bareed("0.6.57");
        fixture_manifested(&cfg, &current);
        let lock_path = cfg.paths.lock_path(&current);
        let plan = Plan {
            config: cfg.clone(),
            dir: current.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("profile"),
            packages: None,
            worker: temp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        #[cfg(windows)]
        let mut child = {
            use std::io::{BufRead, BufReader};
            use std::process::Stdio;
            drop(cfg.paths.lock(&current).unwrap());
            let mut child =
                crate::update::command_without_console(std::env::current_exe().unwrap())
                    .args([
                        "w6_uninstall_keeps_a_waiters_lock_and_unlocks_it",
                        "--nocapture",
                    ])
                    .env(WAITING, &lock_path)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
            let mut output = BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            while !line.contains("waiter ready") {
                assert_ne!(output.read_line(&mut line).unwrap(), 0);
            }
            child.stdout = Some(output.into_inner());
            child
        };
        #[cfg(not(windows))]
        let waiter = cfg.paths.lock(&current).unwrap();
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done.problems.is_empty());
        assert!(!current.exists());
        assert!(
            lock_path.is_file(),
            "uninstall must not remove the lock under a waiter"
        );
        // And the lock must be cleanly unlocked so another process can lock it immediately.
        #[cfg(not(windows))]
        waiter.try_lock().unwrap();
        #[cfg(windows)]
        {
            drop(child.stdin.take());
            assert!(child.wait_with_output().unwrap().status.success());
            fixture_manifested(&cfg, &current);
            run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
            assert!(!base.exists(), "retire the unused lock and empty base");
            let fresh = cfg.paths.lock(&current).unwrap();
            fresh.try_lock().unwrap();
            drop(fresh);
            fixture_manifested(&cfg, &current);
            fs::write(&lock_path, b"personal").unwrap();
            run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
            assert_eq!(fs::read(&lock_path).unwrap(), b"personal");
            fs::write(&lock_path, b"").unwrap();
            fixture_manifested(&cfg, &current);
            fs::write(base.join("mine.pdf"), b"personal").unwrap();
            run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
            assert_eq!(fs::read(base.join("mine.pdf")).unwrap(), b"personal");
            assert!(lock_path.exists());
        }
    }

    #[test]
    fn q1_uninstaller_cleans_stage_via_payload_root_and_preserves_edited_readme_and_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let current = base.join("current");
        let cfg = AppUninstallConfig::bareed("0.6.57");
        fixture(&cfg, &current);

        // Leftover stage folder with real payload root `app/` containing
        // `.maktab-manifest`, an unchanged binary, AND a user-edited README.md.
        let stage = base.join(".bareed-stage-Q1Test");
        let stage_app = stage.join("app");
        let stage_exe = cfg.paths.executable(&stage_app);
        fs::create_dir_all(stage_exe.parent().unwrap()).unwrap();
        fs::write(&stage_exe, b"stage-exe").unwrap();
        fs::write(stage_app.join("README.md"), b"original-stage-readme").unwrap();
        crate::update::owned_tree::write_manifest(
            &stage_app,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        fs::write(stage_app.join("README.md"), b"user-edited-stage-readme").unwrap();
        fs::write(stage.join("ready"), b"").unwrap();

        let plan = Plan {
            config: cfg,
            dir: current,
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("profile"),
            packages: None,
            worker: temp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            !stage_exe.exists(),
            "Q1: unchanged stage executable should be removed"
        );
        assert_eq!(
            fs::read(stage_app.join("README.md")).unwrap(),
            b"user-edited-stage-readme",
            "Q1: uninstaller stage cleanup must preserve edited README.md under app/"
        );
        assert!(
            stage_app
                .join(crate::update::owned_tree::INSTALL_MANIFEST)
                .is_file(),
            "Q1/N1: uninstaller stage cleanup must preserve nested app/.maktab-manifest"
        );
        assert!(
            done.kept.iter().any(|p| p.ends_with("README.md")),
            "Q1: kept stage file must be reported in done.kept: {:?}",
            done.kept
        );
    }

    #[test]
    fn q2_uninstaller_pre_manifest_bareed_removes_unchanged_docs_and_keeps_edited_readme() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("Programs/Bareed");
        let current = base.join("current");
        let cfg = AppUninstallConfig::bareed("0.6.57");
        fixture(&cfg, &current);
        // No `.maktab-manifest` (exact layout of released Bareed 0.6.10..0.6.58).
        assert!(
            !current
                .join(crate::update::owned_tree::INSTALL_MANIFEST)
                .exists()
        );

        // User edited README.md -> MUST BE KEPT AND REPORTED!
        fs::write(current.join("README.md"), b"my-custom-notes-in-readme").unwrap();

        // Add a real unchanged doc hash entry to verify unchanged released docs ARE removed.
        let sample_doc = b"unchanged-released-license-bytes";
        let sample_hex = {
            use sha2::Digest;
            let h = sha2::Sha256::digest(sample_doc);
            let mut s = String::with_capacity(64);
            for b in h {
                use std::fmt::Write;
                let _ = write!(&mut s, "{b:02x}");
            }
            s
        };
        fs::write(current.join("LICENSE.txt"), sample_doc).unwrap();
        let mut cfg_with_sample = cfg;
        cfg_with_sample
            .legacy_doc_hashes
            .push(("LICENSE.txt".into(), sample_hex));

        let plan = Plan {
            config: cfg_with_sample,
            dir: current.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: temp.path().join("profile"),
            packages: None,
            worker: temp.path().join("worker"),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            !current.join("LICENSE.txt").exists(),
            "Q2: unchanged released doc matching embedded SHA-256 should be removed"
        );
        assert_eq!(
            fs::read(current.join("README.md")).unwrap(),
            b"my-custom-notes-in-readme",
            "Q2: edited README.md in pre-manifest Bareed must NEVER be deleted by name alone"
        );
        assert!(done.kept.iter().any(|p| p.ends_with("README.md")));
        assert!(done.problems.iter().any(|p| p.contains("README.md")));
    }

    #[test]
    fn q_exit_code_7_and_program_files_checked_listing_errors() {
        let err = UninstallError::MustCloseManually("close Bareed manually".into());
        assert_eq!(
            err.exit_code(),
            crate::update::closing::EXIT_CLOSE_MANUALLY,
            "typed MustCloseManually must preserve EXIT_CLOSE_MANUALLY (7)"
        );
        assert_eq!(UninstallError::Cancelled.exit_code(), 1);
        assert_eq!(UninstallError::Other("boom".into()).exit_code(), 1);

        // `program_files_checked` must surface listing errors (e.g. parent is a file).
        let temp = tempfile::tempdir().unwrap();
        let not_a_dir = temp.path().join("not-a-dir");
        fs::write(&not_a_dir, b"file").unwrap();
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let (entries, errors) = program_files_checked(&cfg, &not_a_dir);
        assert!(entries.is_empty());
        assert!(
            !errors.is_empty(),
            "listing errors from program_files_checked must be reported"
        );
    }

    /// Builds a genuine MS-SHLLINK binary with `LinkInfo` (UTF-16LE Unicode local
    /// base path, optionally with a `LinkTargetIDList` padding byte to exercise
    /// odd offsets) pointing to `target`.
    fn synthetic_lnk(target: &Path, odd_offset: bool) -> Vec<u8> {
        let mut bytes = vec![0u8; 76];
        bytes[0..4].copy_from_slice(&76u32.to_le_bytes());
        bytes[4..20].copy_from_slice(&LNK_CLSID);
        let flags: u32 = if odd_offset { 0x0001 | 0x0002 } else { 0x0002 };
        bytes[20..24].copy_from_slice(&flags.to_le_bytes());
        if odd_offset {
            // 3-byte IDList (2-byte size + 3 bytes = 5 bytes -> odd offset before LinkInfo)
            bytes.extend_from_slice(&3u16.to_le_bytes());
            bytes.extend_from_slice(&[0x00, 0x00, 0x00]);
        }
        // Build LinkInfo with 36-byte header + ANSI base/suffix + UTF-16LE Unicode base/suffix.
        let path_str = windows_path(target);
        let ansi_bytes: Vec<u8> = path_str
            .chars()
            .map(|c| if c.is_ascii() { c as u8 } else { b'?' })
            .chain([0])
            .collect();
        let uni_bytes: Vec<u8> = path_str
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        let hdr_size = 36u32;
        let vol_id_off = hdr_size;
        let vol_id_bytes = [16u8, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 16, 0, 0, 0];
        let base_ansi_off = vol_id_off + vol_id_bytes.len() as u32;
        let suffix_ansi_off = base_ansi_off + ansi_bytes.len() as u32;
        let base_uni_off = suffix_ansi_off + 1;
        let suffix_uni_off = base_uni_off + uni_bytes.len() as u32;
        let info_size = suffix_uni_off + 2;

        let mut info = Vec::with_capacity(info_size as usize);
        info.extend_from_slice(&info_size.to_le_bytes());
        info.extend_from_slice(&hdr_size.to_le_bytes());
        info.extend_from_slice(&1u32.to_le_bytes()); // VolumeIDAndLocalBasePath
        info.extend_from_slice(&vol_id_off.to_le_bytes());
        info.extend_from_slice(&base_ansi_off.to_le_bytes());
        info.extend_from_slice(&0u32.to_le_bytes());
        info.extend_from_slice(&suffix_ansi_off.to_le_bytes());
        info.extend_from_slice(&base_uni_off.to_le_bytes());
        info.extend_from_slice(&suffix_uni_off.to_le_bytes());
        info.extend_from_slice(&vol_id_bytes);
        info.extend_from_slice(&ansi_bytes);
        info.push(0); // empty ANSI CommonPathSuffix
        info.extend_from_slice(&uni_bytes);
        info.extend_from_slice(&[0, 0]); // empty Unicode CommonPathSuffix
        debug_assert_eq!(info.len(), info_size as usize);
        bytes.extend_from_slice(&info);
        bytes
    }

    /// Builds a genuine MS-SHLLINK binary with Unicode `RELATIVE_PATH` and
    /// `ICON_LOCATION` (matching `harness.rs::probe_shortcut`).
    fn synthetic_relative_lnk(rel_target: &str, icon_location: &str) -> Vec<u8> {
        let mut bytes = vec![0u8; 76];
        bytes[0..4].copy_from_slice(&76u32.to_le_bytes());
        bytes[4..20].copy_from_slice(&LNK_CLSID);
        // HAS_RELATIVE_PATH (0x08) | HAS_ICON_LOCATION (0x40) | IS_UNICODE (0x80) = 0xC8
        bytes[20..24].copy_from_slice(&0x0000_00C8u32.to_le_bytes());
        bytes[60..64].copy_from_slice(&1u32.to_le_bytes());
        for s in [rel_target, icon_location] {
            let units: Vec<u16> = s.encode_utf16().collect();
            bytes.extend_from_slice(&(units.len() as u16).to_le_bytes());
            bytes.extend(units.into_iter().flat_map(u16::to_le_bytes));
        }
        bytes.extend_from_slice(&[0; 4]);
        bytes
    }

    #[test]
    fn review_providers_file_link_empty_dir_and_manifested_dir() {
        let cfg = AppUninstallConfig::bareed("0.6.57");

        // 1. Plain file `providers` -> kept, zero problems.
        let t1 = tempfile::tempdir().unwrap();
        let b1 = t1.path().join("Programs/Bareed");
        let d1 = b1.join("current");
        fixture_manifested(&cfg, &d1);
        fs::write(b1.join("providers"), b"my-providers-file").unwrap();
        let p1 = Plan {
            config: cfg.clone(),
            dir: d1,
            scope: Scope::isolated(),
            start_menu: None,
            profile: t1.path().join("profile"),
            packages: None,
            worker: t1.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done1 = run(&p1, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done1.problems.is_empty());
        assert_eq!(
            fs::read(b1.join("providers")).unwrap(),
            b"my-providers-file"
        );

        // 2. Empty unmanifested directory `providers/` -> kept untouched!
        let t2 = tempfile::tempdir().unwrap();
        let b2 = t2.path().join("Programs/Bareed");
        let d2 = b2.join("current");
        fixture_manifested(&cfg, &d2);
        fs::create_dir(b2.join("providers")).unwrap();
        let p2 = Plan {
            config: cfg.clone(),
            dir: d2,
            scope: Scope::isolated(),
            start_menu: None,
            profile: t2.path().join("profile"),
            packages: None,
            worker: t2.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let _ = run(&p2, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            b2.join("providers").is_dir(),
            "empty user-created providers/ without manifest must stay"
        );

        // 3. Symlink / junction `providers` -> never followed or deleted!
        let t3 = tempfile::tempdir().unwrap();
        let b3 = t3.path().join("Programs/Bareed");
        let d3 = b3.join("current");
        let outside = t3.path().join("outside-providers");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"external").unwrap();
        fixture_manifested(&cfg, &d3);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, b3.join("providers")).unwrap();
        #[cfg(windows)]
        junction(&b3.join("providers"), &outside);
        let p3 = Plan {
            config: cfg.clone(),
            dir: d3,
            scope: Scope::isolated(),
            start_menu: None,
            profile: t3.path().join("profile"),
            packages: None,
            worker: t3.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let _ = run(&p3, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"external");
        assert!(fs::symlink_metadata(b3.join("providers")).is_ok());

        // 4. Manifested `providers/` (files we created) -> cleanly removed!
        let t4 = tempfile::tempdir().unwrap();
        let b4 = t4.path().join("Programs/Bareed");
        let d4 = b4.join("current");
        fixture_manifested(&cfg, &d4);
        let prov4 = b4.join("providers");
        fs::create_dir_all(&prov4).unwrap();
        fs::write(prov4.join("imap.json"), b"{}").unwrap();
        crate::update::owned_tree::write_manifest(
            &prov4,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        let p4 = Plan {
            config: cfg,
            dir: d4,
            scope: Scope::isolated(),
            start_menu: None,
            profile: t4.path().join("profile"),
            packages: None,
            worker: t4.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done4 = run(&p4, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done4.problems.is_empty());
        assert!(!prov4.exists(), "manifested providers/ should be removed");
    }

    #[test]
    fn review_staged_updates_matches_only_exact_updater_artifacts_for_every_app() {
        let tmp = tempfile::tempdir().unwrap();
        for app in [
            "Bareed", "Nosos", "Jadawel", "Wathaeq", "Rosoom", "Shara2e7",
        ] {
            let updates = tmp.path().join(app);
            fs::create_dir_all(&updates).unwrap();
            let owned = [
                format!("{app}Setup-partial.exe"),
                format!("{app}Setup-partial"),
                format!("{app}Setup-partial.json"),
                format!("{app}-partial.tar.gz"),
                format!("{app}-partial.json"),
                format!("{app}Setup-0.6.58-windows-x64.exe"),
                format!("{app}Setup-0.2.0-rc1-windows-arm64.exe"),
                format!("{app}Setup-0.6.58-macos-arm64"),
                format!("{app}-0.2.0-linux-x64.tar.gz"),
            ];
            let unowned = [
                format!("{app}Setup-a1b2c3.exe"),
                format!("{app}Setup-backup.exe"),
                format!("{app}Setup-notes.txt"),
                format!("{app}Setup-my-backup.exe"),
                format!("{app}Setup-12345.exe"),
                format!("{app}Setup-1234567.exe"),
                format!("{app}Setup-custom-windows-x64.exe"),
                format!("{app}-notes.tar.gz"),
                "release-watermark".to_owned(),
                "ملاحظات.txt".to_owned(),
            ];
            for name in &owned {
                fs::write(updates.join(name), b"updater").unwrap();
            }
            for name in &unowned {
                fs::write(updates.join(name), b"user").unwrap();
            }
            // Directory named like an installer artifact must NOT be selected!
            fs::create_dir(updates.join(format!("{app}Setup-0.9.9-windows-x64.exe"))).unwrap();

            assert!(staged_updates(app, &updates).is_empty());
            assert!(staged_updates_with_verifier(app, &updates, |_| true).is_empty());
            let record = updates.join(format!("{app}-partial.json"));
            fs::remove_file(updates.join(format!("{app}Setup-partial.json"))).unwrap();
            let digest = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(b"updater"));
            fs::write(
                &record,
                format!(r#"{{"version":"1.0.0","sha256":"{digest}","used":7}}"#),
            )
            .unwrap();
            let partial = updates.join(format!("{app}Setup-partial.exe"));
            assert_eq!(
                staged_updates_with_verifier(app, &updates, |_| true),
                vec![partial.clone()]
            );
            fs::write(&partial, b"changed").unwrap();
            assert!(staged_updates_with_verifier(app, &updates, |_| true).is_empty());
        }
    }

    #[test]
    fn review_start_menu_and_desktop_shortcuts_verify_target_including_arabic_and_links() {
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let tmp = tempfile::tempdir().unwrap();
        // Use an Arabic user/parent path to verify Unicode UTF-16LE matching at both even and odd offsets.
        let base = tmp.path().join("مستخدم/Programs/Bareed");
        let dir = base.join("current");
        let exe = cfg.paths.executable(&dir);
        let menu = tmp.path().join("StartMenu");
        let desktop = tmp.path().join("Desktop");
        fs::create_dir_all(&menu).unwrap();
        fs::create_dir_all(&desktop).unwrap();

        // 1. Plain non-.lnk text or another app's .lnk in Start Menu -> KEPT!
        fixture_manifested(&cfg, &dir);
        fs::write(menu.join("Bareed.lnk"), b"other application").unwrap();
        let foreign_target = tmp.path().join("OtherApp/Bareed.exe");
        fs::write(
            desktop.join("Bareed.lnk"),
            synthetic_lnk(&foreign_target, false),
        )
        .unwrap();
        let plan1 = Plan {
            config: cfg.clone(),
            dir: dir.clone(),
            scope: Scope {
                desktop: Some(desktop.clone()),
                ..Scope::isolated()
            },
            start_menu: Some(menu.clone()),
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done1 = run(&plan1, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done1.problems.is_empty());
        assert!(
            menu.join("Bareed.lnk").is_file(),
            "foreign Start Menu .lnk kept"
        );
        assert!(
            desktop.join("Bareed.lnk").is_file(),
            "foreign Desktop .lnk kept"
        );

        // 2. Genuine .lnk pointing to our Arabic-path exe (even offset on Start Menu, odd offset on Desktop) -> REMOVED!
        fixture_manifested(&cfg, &dir);
        fs::write(menu.join("Bareed.lnk"), synthetic_lnk(&exe, false)).unwrap();
        fs::write(desktop.join("Bareed.lnk"), synthetic_lnk(&exe, true)).unwrap();
        let done2 = run(&plan1, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done2.problems.is_empty());
        assert!(
            !menu.join("Bareed.lnk").exists(),
            "owned Start Menu .lnk removed"
        );
        assert!(
            !desktop.join("Bareed.lnk").exists(),
            "owned Desktop .lnk removed"
        );

        // 3. Symlinked `.lnk` pointing to our exe -> NEVER followed or deleted!
        #[cfg(unix)]
        {
            fixture_manifested(&cfg, &dir);
            let outside_lnk = tmp.path().join("real.lnk");
            fs::write(&outside_lnk, synthetic_lnk(&exe, false)).unwrap();
            std::os::unix::fs::symlink(&outside_lnk, menu.join("Bareed.lnk")).unwrap();
            let _ = run(&plan1, &AtomicBool::new(false), None, |_, _| {}).unwrap();
            assert!(outside_lnk.is_file());
            assert!(fs::symlink_metadata(menu.join("Bareed.lnk")).is_ok());
        }
    }

    #[test]
    fn review_registry_deletion_refuses_unowned_foreign_entry_and_blocks_real_hkcu_in_tests() {
        // 1. Without MemoryRegistryGuard, accessing registry MUST panic in tests (zero real HKCU touches!).
        let panicked = std::panic::catch_unwind(|| {
            let _ = registry::read(r"Software\MaktabTest-Guard", "Bareed", "DisplayName");
        })
        .is_err();
        assert!(
            panicked,
            "registry access without MemoryRegistryGuard must panic in tests"
        );

        // 2. Foreign entry under the same registry key must NOT be deleted!
        let _reg = registry::use_memory_registry();
        let parent = r"Software\MaktabTest-Mem\Uninstall";
        let cfg = AppUninstallConfig::bareed("0.6.57");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Programs/Bareed/current");
        fixture_manifested(&cfg, &dir);
        registry::write(
            parent,
            &cfg.registry_key,
            &[
                ("DisplayName", Value::Text("Some Other Bareed".into())),
                ("Publisher", Value::Text("Another Vendor".into())),
                ("InstallLocation", Value::Text(r"C:\OtherVendor\App".into())),
                (
                    "UninstallString",
                    Value::Text(r#""C:\OtherVendor\App\uninst.exe""#.into()),
                ),
            ],
        )
        .unwrap();
        let plan = Plan {
            config: cfg.clone(),
            dir: dir.clone(),
            scope: Scope {
                registry: Some(parent.into()),
                ..Scope::isolated()
            },
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done.problems.iter().any(|p| p.contains(&cfg.registry_key)));
        assert_eq!(
            registry::read(parent, &cfg.registry_key, "Publisher"),
            Some(Value::Text("Another Vendor".into())),
            "foreign registry entry must NEVER be deleted"
        );

        // 3. Flat app under `Programs\Nosos` must NOT treat `Programs\OtherApp` as owned!
        let flat_dir = tmp.path().join("Programs/Nosos");
        let other_dir = tmp.path().join("Programs/OtherApp");
        registry::write(
            parent,
            "HamzaLabs.Nosos",
            &[
                ("Publisher", Value::Text("Other Corp".into())),
                ("InstallLocation", Value::Text(windows_path(&other_dir))),
                (
                    "UninstallString",
                    Value::Text(format!(
                        "\"{}\"",
                        windows_path(&other_dir.join("uninst.exe"))
                    )),
                ),
            ],
        )
        .unwrap();
        assert!(
            !registry_entry_owned(
                parent,
                "HamzaLabs.Nosos",
                "Hamza Labs",
                InstallLayout::Flat,
                &flat_dir,
            ),
            "flat registry ownership check must never match sibling Programs\\OtherApp"
        );

        // 4. Owned Hamza Labs entry IS deleted!
        fixture_manifested(&cfg, &dir);
        register(&cfg, &dir, &plan.scope).unwrap();
        assert_eq!(
            registry::read(parent, &cfg.registry_key, "Publisher"),
            Some(Value::Text("Hamza Labs".into()))
        );
        run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(registry::read(parent, &cfg.registry_key, "Publisher"), None);
    }

    #[cfg(windows)]
    #[test]
    fn uninstall_state_files_require_their_contents() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = AppUninstallConfig::bareed("0.6.61");
        let base = tmp.path().join("Programs/Bareed");
        let dir = base.join("current");
        let quit = cfg.paths.quit_request(&dir);
        let failure = cfg.paths.failure_path(&dir);
        let launcher = base.join(".bareed-recover");
        let plan = Plan {
            config: cfg,
            dir,
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        fixture_manifested(&plan.config, &plan.dir);
        for path in [&quit, &failure, &launcher] {
            fs::write(path, b"personal notes").unwrap();
        }
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        for path in [&quit, &failure, &launcher] {
            assert_eq!(fs::read(path).unwrap(), b"personal notes");
            assert!(done.kept.contains(path));
        }
        fixture_manifested(&plan.config, &plan.dir);
        fs::write(&quit, b"").unwrap();
        fs::write(&failure, b"maktab-update-failure-v1\nfailed").unwrap();
        run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(!quit.exists() && !failure.exists());
        assert_eq!(fs::read(launcher).unwrap(), b"personal notes");
    }

    #[test]
    fn review_state_files_never_delete_directories_or_links_and_old_bareed_uninstalls_fully() {
        let _reg = registry::use_memory_registry();
        let mut cfg = AppUninstallConfig::bareed("0.6.57");
        let exe_rel = cfg.paths.executable(Path::new(""));
        cfg.legacy_doc_hashes.push((
            exe_rel.to_string_lossy().into_owned(),
            format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest([7u8; 3000])),
        ));
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Programs/Bareed");
        let dir = base.join("current");
        let menu = tmp.path().join("StartMenu");
        let profile = tmp.path().join("Profile/Desktop");
        fs::create_dir_all(&menu).unwrap();
        fs::create_dir_all(profile.join("updates")).unwrap();

        // Pre-manifest old Bareed install + owned Start Menu shortcut + staged installer + directory named `.bareed-quit`!
        fixture(&cfg, &dir);
        fs::create_dir(base.join(".bareed-quit")).unwrap();
        fs::write(base.join(".bareed-quit/user.txt"), b"keep").unwrap();
        let exe = cfg.paths.executable(&dir);
        fs::write(menu.join("Bareed.lnk"), synthetic_lnk(&exe, false)).unwrap();
        fs::write(
            profile.join("updates/BareedSetup-0.6.58-windows-x64.exe"),
            b"bin",
        )
        .unwrap();
        fs::write(profile.join("updates/BareedSetup-partial.exe"), b"part").unwrap();
        fs::write(profile.join("updates/BareedSetup-partial"), b"oldpart").unwrap();
        fs::write(profile.join("updates/BareedSetup-partial.json"), b"{}").unwrap();
        let parent = r"Software\MaktabTest-OldBareed\Uninstall";
        let scope = Scope {
            registry: Some(parent.into()),
            ..Scope::isolated()
        };
        register(&cfg, &dir, &scope).unwrap();

        let plan = Plan {
            config: cfg.clone(),
            dir: dir.clone(),
            scope,
            start_menu: Some(menu.clone()),
            profile: profile.clone(),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(!exe.exists(), "old pre-manifest Bareed.exe removed");
        assert!(
            !cfg.paths.marker(&dir).exists(),
            "old pre-manifest valid .bareed-version removed"
        );
        // Without a manifest (and not running from BareedUninstall.exe), BareedUninstall.exe
        // has no proof in-process and is kept & reported (real runs prove it via current_exe).
        assert!(dir.join("BareedUninstall.exe").is_file());
        assert!(done.kept.iter().any(|p| p.ends_with("BareedUninstall.exe")));
        assert!(
            !menu.join("Bareed.lnk").exists(),
            "owned Start Menu .lnk removed"
        );
        assert!(
            profile
                .join("updates/BareedSetup-0.6.58-windows-x64.exe")
                .exists()
        );
        assert!(profile.join("updates/BareedSetup-partial.exe").exists());
        assert!(profile.join("updates/BareedSetup-partial").exists());
        assert!(profile.join("updates/BareedSetup-partial.json").exists());
        assert!(registry::read(parent, &cfg.registry_key, "DisplayName").is_none());
        assert_eq!(
            fs::read(base.join(".bareed-quit/user.txt")).unwrap(),
            b"keep",
            "directory named .bareed-quit must not be deleted"
        );
    }

    #[test]
    fn probe_1_shortcut_keeps_foreign_target_with_our_icon_and_removes_relative_target_with_other_icon()
     {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Bareed");
        let dir = base.join("current");
        let menu = tmp.path().join("menu");
        fs::create_dir_all(&menu).unwrap();
        fs::write(tmp.path().join("Other.exe"), b"other").unwrap();

        // (a) Shortcut targeting `..\Other.exe` that uses our exe as its icon -> MUST STAY!
        fixture_manifested(&cfg, &dir);
        let exe = cfg.paths.executable(&dir);
        let exe_rel = exe.strip_prefix(tmp.path()).unwrap();
        let rel_target = format!(r"..\{}", exe_rel.to_string_lossy().replace('/', "\\"));
        let foreign_lnk = menu.join("Bareed.lnk");
        fs::write(
            &foreign_lnk,
            synthetic_relative_lnk(r"..\Other.exe", &windows_path(&exe)),
        )
        .unwrap();
        let plan = Plan {
            config: cfg.clone(),
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: Some(menu.clone()),
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done.problems.is_empty());
        assert!(
            foreign_lnk.is_file(),
            "probe 1: foreign shortcut using Bareed icon must stay"
        );

        // (b) Relative shortcut targeting our exe with another icon -> MUST GO!
        fixture_manifested(&cfg, &dir);
        fs::write(
            &foreign_lnk,
            synthetic_relative_lnk(&rel_target, r"C:\Windows\System32\shell32.dll"),
        )
        .unwrap();
        let done2 = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done2.problems.is_empty());
        assert!(
            !foreign_lnk.exists(),
            "probe 1: relative shortcut targeting our exe with another icon must be removed"
        );

        // (c) Corrupt / truncated shortcut -> MUST STAY!
        fixture_manifested(&cfg, &dir);
        let mut corrupt = vec![0u8; 76];
        corrupt[0..4].copy_from_slice(&76u32.to_le_bytes());
        corrupt[4..20].copy_from_slice(&LNK_CLSID);
        corrupt[20..24].copy_from_slice(&0x0000_0008u32.to_le_bytes()); // HAS_RELATIVE_PATH but truncated
        fs::write(&foreign_lnk, &corrupt).unwrap();
        run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            foreign_lnk.is_file(),
            "probe 1: unreadable/truncated shortcut must stay"
        );
    }

    #[test]
    fn released_registrations_require_both_exact_commands_and_all_fields() {
        let tmp = tempfile::tempdir().unwrap();
        for app in [
            "Bareed", "Nosos", "Wathaeq", "Jadawel", "Shara2e7", "Rosoom",
        ] {
            let base = tmp.path().join("Programs with spaces").join(app);
            let (layout, dir, exe) = if app == "Bareed" {
                (
                    InstallLayout::Versioned,
                    base.join("current"),
                    "BareedUninstall.exe",
                )
            } else {
                (InstallLayout::Flat, base.clone(), "uninstall.exe")
            };
            fs::create_dir_all(&dir).unwrap();
            let target = dir.join(exe);
            let recovery = base.with_file_name(format!(".{app}-uninstall-recovery.exe"));
            for path in [&target, &recovery] {
                fs::write(path, b"worker").unwrap();
                let cmd = format!("\"{}\"", windows_path(path));
                let good = RegistryOwnershipSnapshot {
                    values: [
                        Some(Value::Text("Hamza Labs".into())),
                        Some(Value::Text(windows_path(&base))),
                        Some(Value::Text(cmd.clone())),
                        Some(Value::Text(format!("{cmd} --quiet"))),
                    ],
                };
                let owned = |snap: &RegistryOwnershipSnapshot| {
                    registry_snapshot_owned(snap, "Hamza Labs", layout, &dir, exe)
                };
                assert_eq!(
                    owned(&good),
                    path == &target || layout == InstallLayout::Flat
                );
                for i in 0..4 {
                    for value in [
                        None,
                        Some(Value::Number(1)),
                        Some(Value::Text("foreign".into())),
                    ] {
                        let mut bad = good.clone();
                        bad.values[i] = value;
                        assert!(!owned(&bad));
                    }
                }
                for (i, value) in [
                    (2, windows_path(path)),
                    (2, format!("{cmd} --other")),
                    (3, cmd.clone()),
                    (3, format!("{cmd} --quiet extra")),
                    (
                        3,
                        format!("\"{}\" --quiet", windows_path(&base.join("other.exe"))),
                    ),
                ] {
                    let mut bad = good.clone();
                    bad.values[i] = Some(Value::Text(value));
                    assert!(!owned(&bad));
                }
            }
        }
    }

    #[test]
    fn probe_2_publisher_alone_never_proves_registry_ownership() {
        let _reg = registry::use_memory_registry();
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);

        // (a) Matching Publisher, different InstallLocation -> NOT owned!
        registry::write(
            "fake",
            "Bareed",
            &[
                ("Publisher", Value::Text("Hamza Labs".into())),
                (
                    "InstallLocation",
                    Value::Text(windows_path(&tmp.path().join("another"))),
                ),
            ],
        )
        .unwrap();
        assert!(
            !registry_entry_owned("fake", "Bareed", "Hamza Labs", cfg.paths.layout, &dir),
            "probe 2: Publisher + foreign InstallLocation must not count as owned"
        );

        // (b) Matching Publisher ONLY (no InstallLocation / UninstallString) -> NOT owned!
        registry::write(
            "fake",
            "BareedOnlyPub",
            &[("Publisher", Value::Text("Hamza Labs".into()))],
        )
        .unwrap();
        assert!(
            !registry_entry_owned(
                "fake",
                "BareedOnlyPub",
                "Hamza Labs",
                cfg.paths.layout,
                &dir
            ),
            "probe 2: Publisher alone must never prove ownership"
        );

        // (c) Matching InstallLocation + different Publisher -> NOT owned!
        registry::write(
            "fake",
            "BareedWrongPub",
            &[
                ("Publisher", Value::Text("Other Vendor".into())),
                (
                    "InstallLocation",
                    Value::Text(windows_path(dir.parent().unwrap())),
                ),
            ],
        )
        .unwrap();
        assert!(
            !registry_entry_owned(
                "fake",
                "BareedWrongPub",
                "Hamza Labs",
                cfg.paths.layout,
                &dir
            ),
            "probe 2: conflicting Publisher must be rejected even when location matches"
        );

        // Location plus publisher alone is insufficient.
        registry::write(
            "fake",
            "BareedOwned",
            &[
                ("Publisher", Value::Text("Hamza Labs".into())),
                (
                    "InstallLocation",
                    Value::Text(windows_path(dir.parent().unwrap())),
                ),
            ],
        )
        .unwrap();
        assert!(!registry_entry_owned(
            "fake",
            "BareedOwned",
            "Hamza Labs",
            cfg.paths.layout,
            &dir
        ));
        registry::write("fake", "BareedOwned", &cfg.entry(&dir, 0)).unwrap();
        assert!(registry_entry_owned(
            "fake",
            "BareedOwned",
            "Hamza Labs",
            cfg.paths.layout,
            &dir
        ));
    }

    #[test]
    fn probe_3_changed_uninstaller_is_kept_and_reported_while_matching_is_removed() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);
        crate::update::owned_tree::write_manifest(
            &dir,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();

        // Replace BareedUninstall.exe with user content after manifest was written.
        let uninst = dir.join("BareedUninstall.exe");
        fs::write(&uninst, b"mine").unwrap();
        let plan = Plan {
            config: cfg.clone(),
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(
            fs::read(&uninst).unwrap(),
            b"mine",
            "probe 3: modified uninstaller must be kept"
        );
        assert!(
            done.kept.iter().any(|p| p.ends_with("BareedUninstall.exe")),
            "probe 3: kept modified uninstaller must be reported in done.kept: {:?}",
            done.kept
        );
        assert!(
            done.problems
                .iter()
                .any(|p| p.contains("BareedUninstall.exe")),
            "probe 3: kept modified uninstaller must be reported in done.problems: {:?}",
            done.problems
        );

        // Second uninstall run must STILL keep it (N1: manifest stayed).
        let done2 = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(fs::read(&uninst).unwrap(), b"mine");
        assert!(
            done2
                .kept
                .iter()
                .any(|p| p.ends_with("BareedUninstall.exe")),
            "probe 3: second run must still keep and report modified uninstaller"
        );

        // Fresh manifest matching uninstaller -> cleanly removed!
        let tmp2 = tempfile::tempdir().unwrap();
        let dir2 = tmp2.path().join("Bareed/current");
        fixture(&cfg, &dir2);
        crate::update::owned_tree::write_manifest(
            &dir2,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        let plan2 = Plan {
            config: cfg,
            dir: dir2.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp2.path().join("profile"),
            packages: None,
            worker: tmp2.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done_ok = run(&plan2, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done_ok.problems.is_empty());
        assert!(!dir2.exists());
    }

    #[cfg(windows)]
    #[test]
    fn receipt_rejects_replaced_uninstaller_and_unlisted_personal_file() {
        use sha2::{Digest, Sha256};
        let cfg = AppUninstallConfig::bareed("0.6.61");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);
        let worker = dir.join("BareedUninstall.exe");
        let note = dir.join("mine.pdf");
        let hash = format!("{:x}", Sha256::digest([7u8; 3000]));
        let body = format!(
            "Bareed.exe:{hash};BareedUninstall.exe:{:x};mine.pdf:{:x};",
            Sha256::digest(b"original"),
            Sha256::digest(b"mine")
        );
        let receipt = dir.with_file_name(format!(".bareed-files-{hash}"));
        fs::write(
            &receipt,
            format!("{:x}\n{body}", Sha256::digest(body.as_bytes())),
        )
        .unwrap();
        fs::write(&worker, b"replacement").unwrap();
        fs::write(&note, b"mine").unwrap();
        let plan = Plan {
            config: cfg,
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(!dir.join("Bareed.exe").exists());
        assert!(done.kept.contains(&worker) && done.kept.contains(&note));
        assert_eq!(fs::read(worker).unwrap(), b"replacement");
        assert_eq!(fs::read(note).unwrap(), b"mine");
    }

    #[test]
    fn unrecorded_download_is_silently_preserved_even_if_signed() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        let updates = tmp.path().join("profile/updates");
        fs::create_dir_all(updates.join("nested")).unwrap();
        fixture_manifested(&cfg, &dir);
        let legacy = updates.join("BareedSetup-a1b2c3.exe");
        let backup = updates.join("BareedSetup-backup.exe");
        let notes = updates.join("BareedSetup-notes.txt");
        let nested = updates.join("nested/BareedSetup-a1b2c3.exe");
        fs::write(&legacy, b"unsigned-fixture").unwrap();
        fs::write(&backup, b"user-backup").unwrap();
        fs::write(&notes, b"user notes").unwrap();
        fs::write(&nested, b"nested").unwrap();

        // Without valid publisher signature proof, unsigned 6-alnum files (including
        // `BareedSetup-backup.exe` and unsigned `BareedSetup-a1b2c3.exe`) MUST survive!
        let plan = Plan {
            config: cfg,
            dir,
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(!done.kept.contains(&legacy) && !done.kept.contains(&backup));
        assert!(done.problems.is_empty());
        assert_eq!(fs::read(&legacy).unwrap(), b"unsigned-fixture");
        assert_eq!(fs::read(&backup).unwrap(), b"user-backup");
        assert_eq!(fs::read(&notes).unwrap(), b"user notes");
        assert_eq!(fs::read(&nested).unwrap(), b"nested");

        assert!(staged_updates_with_verifier("Bareed", &updates, |_| true).is_empty());
    }

    #[test]
    fn linked_menu_is_refused_but_direct_redirected_folder_works() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("app.exe");
        fs::write(&target, b"app").unwrap();
        let actual = tmp.path().join("Redirected");
        let alias = tmp.path().join("menu");
        fs::create_dir(&actual).unwrap();
        #[cfg(windows)]
        junction(&alias, &actual);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&actual, &alias).unwrap();
        let link = actual.join("App.lnk");
        fs::write(&link, synthetic_lnk(&target, false)).unwrap();
        let digest = shortcut_digest_if_opens(&link, &target).unwrap();
        assert!(!shortcut_opens(&alias.join("App.lnk"), &target));
        remove_verified_shortcut(&alias.join("App.lnk"), digest).unwrap();
        assert!(link.is_file());
        remove_verified_shortcut(&link, digest).unwrap();
        assert!(!link.exists());
    }

    #[test]
    fn probe_5_case_insensitive_managed_folder_names_on_windows_only() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Bareed");

        // Windows policy matches `.BAREED-PREVIOUS` / `.BAREED-STAGE-Ab12Cd` case-insensitively;
        // Unix policy requires exact lowercase case!
        assert_eq!(
            classify_program_entry_for(&cfg, &base, ".BAREED-PREVIOUS", true),
            Some(ProgramEntryKind::ManagedDir)
        );
        assert_eq!(
            classify_program_entry_for(&cfg, &base, ".BAREED-PREVIOUS", false),
            None
        );
        assert_eq!(
            classify_program_entry_for(&cfg, &base, ".BAREED-STAGE-Ab12Cd", true),
            Some(ProgramEntryKind::StageDir)
        );
        assert_eq!(
            classify_program_entry_for(&cfg, &base, ".BAREED-STAGE-Ab12Cd", false),
            None
        );

        // End-to-end check on current OS:
        let dir = base.join("current");
        fixture(&cfg, &dir);
        fs::create_dir(base.join(".BAREED-PREVIOUS")).unwrap();
        fs::write(base.join(".BAREED-PREVIOUS/Bareed.exe"), b"old").unwrap();
        crate::update::owned_tree::write_manifest(
            &base.join(".BAREED-PREVIOUS"),
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        let plan = Plan {
            config: cfg,
            dir,
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        if cfg!(windows) {
            assert!(
                !base.join(".BAREED-PREVIOUS/Bareed.exe").exists(),
                "probe 5: Windows must remove .BAREED-PREVIOUS case-insensitively"
            );
        } else {
            assert!(
                base.join(".BAREED-PREVIOUS/Bareed.exe").is_file(),
                "probe 5: Unix must treat .BAREED-PREVIOUS case-sensitively and keep it"
            );
        }
    }

    #[test]
    fn probe_6_and_7_marker_always_removed_and_unrelated_empty_folder_stays() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);
        let personal = dir.join("personal.txt");
        let empty_user = dir.join("my-empty-folder");
        fs::write(&personal, b"user").unwrap();
        fs::create_dir(&empty_user).unwrap();
        let marker = cfg.paths.marker(&dir);
        assert!(marker.is_file(), "fixture must create version marker");
        let plan = Plan {
            config: cfg,
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done1 = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        let done2 = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(fs::read(&personal).unwrap(), b"user");
        assert!(
            !marker.exists(),
            "probe 6: .bareed-version must be removed even when personal files keep the folder"
        );
        assert!(
            empty_user.is_dir(),
            "probe 7: unrelated empty user folder must stay"
        );
        assert!(done1.kept.iter().any(|p| p.ends_with("my-empty-folder")));
        assert!(done2.kept.iter().any(|p| p.ends_with("personal.txt")));
    }

    #[test]
    fn probe_8_delete_data_ruling_default_off_and_removes_whole_app_folder_without_following_links()
    {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        let profile = tmp.path().join("profile/Bareed/Desktop");
        let outside = tmp.path().join("outside-docs");
        fs::create_dir_all(profile.join("updates")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("important.txt"), b"external").unwrap();
        let user_note = profile.join("updates/BareedSetup-notes.txt");
        fs::write(&user_note, b"mine").unwrap();

        // 1. Default (delete_data = false): leaves the entire profile folder intact.
        fixture(&cfg, &dir);
        let mut plan = Plan {
            config: cfg.clone(),
            dir: dir.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: profile.clone(),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(fs::read(&user_note).unwrap(), b"mine");

        // 2. When ticked (delete_data = true): removes the whole app data folder
        //    (including files someone put there), unlinks any link/junction inside
        //    WITHOUT following it or touching external files.
        fixture(&cfg, &dir);
        let link_inside = profile.join("linked-folder");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link_inside).unwrap();
        #[cfg(windows)]
        junction(&link_inside, &outside);
        plan.delete_data = true;
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            !profile.exists(),
            "ruling 8: delete_data=true removes the entire app data folder"
        );
        assert!(!user_note.exists());
        assert_eq!(
            fs::read(outside.join("important.txt")).unwrap(),
            b"external",
            "ruling 8: link/junction inside profile must never be followed"
        );
        let _ = done;
    }

    #[test]
    fn review2_no_manifest() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);
        let f = dir.join("BareedUninstall.exe");
        fs::write(&f, b"mine").unwrap();
        let exe = cfg.paths.executable(&dir);
        fs::write(&exe, b"personal").unwrap();
        let plan = Plan {
            config: cfg,
            dir,
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"personal");
        assert!(done.kept.contains(&exe));
        assert_eq!(
            fs::read(&f).unwrap(),
            b"mine",
            "review2 no_manifest: missing manifest is no proof to delete uninstaller"
        );
        assert!(
            done.kept.iter().any(|p| p.ends_with("BareedUninstall.exe")),
            "review2 no_manifest: unproven uninstaller must be reported in done.kept: {:?}",
            done.kept
        );
    }

    #[test]
    fn review2_root_link() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("vault"), b"personal").unwrap();
        let profile = tmp.path().join("profile");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &profile).unwrap();
        #[cfg(windows)]
        junction(&profile, &outside);
        let plan = Plan {
            config: cfg,
            dir,
            scope: Scope::isolated(),
            start_menu: None,
            profile: profile.clone(),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: true,
            say: english,
        };
        let kept = remove_profile_data(&plan).unwrap();
        assert!(
            !profile.exists() && fs::symlink_metadata(&profile).is_err(),
            "review2 root_link: link itself must be removed when delete_data=true"
        );
        assert_eq!(
            fs::read(outside.join("vault")).unwrap(),
            b"personal",
            "review2 root_link: must never traverse linked profile folder"
        );
        assert!(
            kept.iter().any(|p| p == &outside.canonicalize().unwrap()),
            "review2 root_link: must report where linked data still is: {kept:?}"
        );
    }

    #[test]
    fn review2_linked_parent_off() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);
        let outside = tmp.path().join("outside");
        fs::create_dir_all(outside.join("updates")).unwrap();
        let f = outside.join("updates/BareedSetup-backup.exe");
        fs::write(&f, b"personal").unwrap();
        let profile = tmp.path().join("profile");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &profile).unwrap();
        #[cfg(windows)]
        junction(&profile, &outside);
        let plan = Plan {
            config: cfg,
            dir,
            scope: Scope::isolated(),
            start_menu: None,
            profile,
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(
            fs::read(&f).unwrap(),
            b"personal",
            "review2 linked_parent_off: must never traverse linked profile or delete unsigned BareedSetup-backup.exe"
        );
    }

    #[test]
    fn review2_truncated_icon() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);
        let l = tmp.path().join("test.lnk");
        let mut b = synthetic_relative_lnk(r"Bareed\current\Bareed.exe", "other.ico");
        b.truncate(b.len() - 14);
        fs::write(&l, b).unwrap();
        assert!(
            !shortcut_opens(&l, &cfg.paths.executable(&dir)),
            "review2 truncated_icon: truncated icon field must fail parsing"
        );
    }

    #[test]
    fn review2_spaced_target() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);
        let l = tmp.path().join("test.lnk");
        let foreign = tmp.path().join(r" Bareed/current/Bareed.exe");
        fs::create_dir_all(foreign.parent().unwrap()).unwrap();
        fs::write(&foreign, b"other").unwrap();
        fs::write(
            &l,
            synthetic_relative_lnk(r" Bareed\current\Bareed.exe", "other.ico"),
        )
        .unwrap();
        assert!(
            !shortcut_opens(&l, &cfg.paths.executable(&dir)),
            "review2 spaced_target: leading space in target must not be trimmed"
        );
    }

    #[test]
    fn review2_foreign_command() {
        let _r = registry::use_memory_registry();
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);
        registry::write(
            "fake",
            "Bareed",
            &[(
                "UninstallString",
                Value::Text(format!("\"{}\"", windows_path(&dir.join("OtherApp.exe")))),
            )],
        )
        .unwrap();
        assert!(
            !registry_entry_owned("fake", "Bareed", "Hamza Labs", cfg.paths.layout, &dir),
            "review2 foreign_command: UninstallString pointing at OtherApp.exe in current/ is not ours"
        );
    }

    #[test]
    fn review2_stale_check() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);
        crate::update::owned_tree::write_manifest(
            &dir,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        let f = dir.join("BareedUninstall.exe");
        let expected_sha =
            crate::update::owned_tree::manifest_expected_digest(&dir, "BareedUninstall.exe")
                .unwrap();
        fs::write(&f, b"mine").unwrap();
        let plan = Plan {
            config: cfg,
            dir,
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let out = finish(&plan, true, true, Some(expected_sha)).unwrap();
        assert_eq!(
            out.kept_uninstaller.as_deref(),
            Some(f.as_path()),
            "review2 stale_check: modified uninstaller must be reported as kept"
        );
        assert_eq!(
            fs::read(&f).unwrap(),
            b"mine",
            "review2 stale_check: file modified after check must be restored and kept"
        );
    }

    #[test]
    fn review2_edited_marker() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        // (a) Pre-manifest edited marker ("mine" does not parse as semver) -> MUST BE KEPT & REPORTED!
        let tmp_pre = tempfile::tempdir().unwrap();
        let dir_pre = tmp_pre.path().join("Bareed/current");
        fixture(&cfg, &dir_pre);
        let marker_pre = cfg.paths.marker(&dir_pre);
        fs::write(&marker_pre, b"mine").unwrap();
        fs::write(dir_pre.join("personal"), b"personal").unwrap();
        let plan_pre = Plan {
            config: cfg.clone(),
            dir: dir_pre.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp_pre.path().join("profile"),
            packages: None,
            worker: tmp_pre.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done_pre = run(&plan_pre, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(
            fs::read(&marker_pre).unwrap(),
            b"mine",
            "review2 edited_marker (pre-manifest): non-semver marker must be kept"
        );
        assert!(done_pre.kept.iter().any(|p| p == &marker_pre));

        // (b) Manifested edited marker ("mine") -> MUST BE KEPT & REPORTED!
        let tmp_m = tempfile::tempdir().unwrap();
        let dir_m = tmp_m.path().join("Bareed/current");
        fixture(&cfg, &dir_m);
        crate::update::owned_tree::write_manifest(
            &dir_m,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        let marker_m = cfg.paths.marker(&dir_m);
        fs::write(&marker_m, b"mine").unwrap();
        fs::write(dir_m.join("personal"), b"personal").unwrap();
        let plan_m = Plan {
            config: cfg.clone(),
            dir: dir_m.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp_m.path().join("profile"),
            packages: None,
            worker: tmp_m.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done_m = run(&plan_m, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert_eq!(
            fs::read(&marker_m).unwrap(),
            b"mine",
            "review2 edited_marker (manifest): non-semver marker must be kept"
        );
        assert!(done_m.kept.iter().any(|p| p == &marker_m));

        // (c) Valid semver marker ("0.6.59\n") even if bumped from manifest -> MUST BE REMOVED while personal stays!
        let tmp_ok = tempfile::tempdir().unwrap();
        let dir_ok = tmp_ok.path().join("Bareed/current");
        fixture(&cfg, &dir_ok);
        crate::update::owned_tree::write_manifest(
            &dir_ok,
            crate::update::owned_tree::DEFAULT_MAX_MANIFEST_BYTES,
        )
        .unwrap();
        let marker_ok = cfg.paths.marker(&dir_ok);
        fs::write(&marker_ok, b"0.6.59\n").unwrap();
        fs::write(dir_ok.join("personal"), b"personal").unwrap();
        let plan_ok = Plan {
            config: cfg,
            dir: dir_ok.clone(),
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp_ok.path().join("profile"),
            packages: None,
            worker: tmp_ok.path().to_owned(),
            delete_data: false,
            say: english,
        };
        run(&plan_ok, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            !marker_ok.exists(),
            "review2 edited_marker: valid semver marker must be removed"
        );
        assert_eq!(fs::read(dir_ok.join("personal")).unwrap(), b"personal");
    }

    #[test]
    fn review2_empty_updates() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);
        let updates = tmp.path().join("profile/updates");
        fs::create_dir_all(&updates).unwrap();
        let plan = Plan {
            config: cfg,
            dir,
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            updates.is_dir(),
            "review2 empty_updates: empty updates/ with zero removed files must stay"
        );
    }

    #[test]
    fn review2_empty_previous() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);
        let prev = dir.parent().unwrap().join(".BAREED-PREVIOUS");
        fs::create_dir(&prev).unwrap();
        let plan = Plan {
            config: cfg,
            dir,
            scope: Scope::isolated(),
            start_menu: None,
            profile: tmp.path().join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(
            prev.is_dir(),
            "review2 empty_previous: empty unmanifested .BAREED-PREVIOUS must stay"
        );
    }

    #[cfg(windows)]
    #[test]
    fn same_path_short_names_case_and_trailing_separator() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

        let _reg = registry::use_memory_registry();
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("A long installation path");
        let base = root.join("Bareed");
        let dir = base.join("current");
        let menu = root.join("StartMenu");
        fs::create_dir_all(&menu).unwrap();
        fixture_manifested(&cfg, &dir);

        let long = fs::canonicalize(&dir).unwrap();
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
        let mut buf = vec![0u16; 32768];
        let n = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) }
            as usize;
        assert!(n > 0 && n < buf.len());
        // Volumes with 8.3 short names disabled return the original spelling;
        // either way `same_path` compares volume serial + file ID.
        let short = PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]));
        let mixed = short.with_file_name("CuRrEnT");
        let long_exe = cfg.paths.executable(&long);

        assert!(same_path(&mixed.join("BAREED.EXE"), &long_exe, false));
        assert!(same_path(
            Path::new(&format!("{}\\", windows_path(mixed.parent().unwrap()))),
            long.parent().unwrap(),
            true
        ));
        assert!(!same_path(Path::new("Bareed.exe"), &long_exe, false));
        assert!(!same_path(
            &short.join("absent/../Bareed.exe"),
            &long_exe,
            false
        ));
        assert!(!same_path(&short.join("Bareed.exe."), &long_exe, false));
        assert!(!same_path(&short.join("Bareed.exe "), &long_exe, false));
        assert!(!same_path(&short.join("other.exe"), &long_exe, false));

        // Registry written with mixed/short path + trailing backslash on InstallLocation
        // and shortcut written with mixed/short target MUST both be recognized and removed
        // when uninstall runs against `long`.
        let mut values = cfg.entry(&mixed, 1);
        for (key, value) in &mut values {
            if *key == "InstallLocation" {
                *value = Value::Text(format!("{}\\", windows_path(mixed.parent().unwrap())));
            }
        }
        registry::write("fake", &cfg.registry_key, &values).unwrap();
        let link = menu.join("Bareed.lnk");
        fs::write(&link, synthetic_lnk(&mixed.join("BAREED.EXE"), false)).unwrap();

        let plan = Plan {
            config: cfg.clone(),
            dir: long,
            scope: Scope {
                registry: Some("fake".into()),
                ..Scope::isolated()
            },
            start_menu: Some(menu),
            profile: root.join("profile"),
            packages: None,
            worker: tmp.path().to_owned(),
            delete_data: false,
            say: english,
        };
        let done = run(&plan, &AtomicBool::new(false), None, |_, _| {}).unwrap();
        assert!(done.problems.is_empty(), "{:?}", done.problems);
        assert!(
            !link.exists(),
            "shortcut targeting 8.3/mixed-case equivalent of our exe must be removed"
        );
        assert!(
            registry::read("fake", &cfg.registry_key, "UninstallString").is_none(),
            "registry entry with 8.3/trailing-slash path must be removed"
        );
    }

    #[test]
    fn same_path_missing_target_requires_verified_parent_and_rejects_unresolved() {
        let cfg = AppUninstallConfig::bareed("0.6.60");
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Bareed/current");
        fixture(&cfg, &dir);
        let app = cfg.paths.executable(&dir);
        let long_app = fs::canonicalize(&app).unwrap();
        fs::remove_file(&app).unwrap();

        assert!(
            same_path(&long_app, &app, false),
            "both missing under the same verified parent with matching filename must match"
        );
        assert!(
            !same_path(&dir.join("missing.exe"), &app, false),
            "different missing leaf name must never match"
        );
        let absent = tmp.path().join("unknown/Bareed.exe");
        assert!(
            !same_path(&absent, &absent, false),
            "unresolved missing parent must never match (kept)"
        );
        let absent_dir = tmp.path().join("unknown/sub");
        assert!(
            !same_path(&absent_dir, &absent_dir, true),
            "unresolved missing directory parent must never match (kept)"
        );
    }
}
