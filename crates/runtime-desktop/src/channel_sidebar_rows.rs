//! Plugin-injected sidebar rows measured by the Windows channel list.
//!
//! Supports both Discord 2.0.101652+ (`Vec<f32>` pixel heights and
//! `ChannelRowView::render` returning `AnyElement` directly) and earlier
//! Windows Phoenix builds (`Vec<HeightEntry>` quarter-pixel heights and
//! `Div::into_any` conversion).

use std::{
   cell::Cell,
   collections::{
      BTreeMap,
      BTreeSet,
   },
   ffi::c_void,
   ptr,
   sync::{
      Arc,
      Mutex,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         Ordering,
      },
      mpsc,
   },
};

use phoenix_hook::{
   image::Image,
   x86::Abi,
};
use phoenix_runtime::{
   js::{
      image_allowed,
      restart_budget,
   },
   permissions::web_url,
};
use phoenix_sigs::locate::channel::{
   self,
   HeightKind,
};
use rquickjs::{
   Array,
   CatchResultExt,
   Ctx,
   Exception,
   Function,
   Object,
   Value,
   function::Opt,
};

use crate::{
   gpui::{
      self,
      Icon,
      Piece,
      RawAnyElement,
      RawDiv,
   },
   js::Desktop,
};

type RenderDiv =
   unsafe extern "C" fn(*mut RawDiv, *mut c_void, *mut c_void, *mut c_void) -> *mut RawDiv;
type RenderAny = unsafe extern "C" fn(
   *mut RawAnyElement,
   *mut c_void,
   *mut c_void,
   *mut c_void,
) -> *mut RawAnyElement;
type Convert = unsafe extern "C" fn(*mut RawAnyElement, *mut RawDiv) -> *mut RawAnyElement;
type CollectQuarters =
   unsafe extern "C" fn(*mut HeightVector, *const HeightInput) -> *mut HeightVector;
type CollectF32 =
   unsafe extern "C" fn(*mut HeightVecF32, *const CollectInputF32) -> *mut HeightVecF32;
type ItemHeightFn = unsafe extern "C" fn(*const u8, *const u8, usize, usize, usize, f32) -> f32;
type RowSize = unsafe extern "C" fn(*const u8) -> f32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
   Text,
   Voice,
   Stage,
   Announcement,
   Forum,
   Media,
   Category,
}

impl Kind {
   const COUNT: usize = 7;

   const fn from_channel_type(ty: u16) -> Self {
      match ty {
         2 => Self::Voice,
         5 => Self::Announcement,
         13 => Self::Stage,
         15 => Self::Forum,
         16 => Self::Media,
         _ => Self::Text,
      }
   }

   const fn fallback(self) -> Self {
      match self {
         Self::Stage => Self::Voice,
         _ => Self::Text,
      }
   }

   const fn icon(self) -> Option<&'static str> {
      Some(match self {
         Self::Text => "icons/Text.svg",
         Self::Voice => "icons/VoiceNormal.svg",
         Self::Stage => "icons/Stage.svg",
         Self::Announcement => "icons/Announcements.svg",
         Self::Forum => "icons/Forum.svg",
         Self::Media => "icons/Images.svg",
         Self::Category => return None,
      })
   }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Badge {
   #[default]
   Lock,
   Hidden,
   None,
}

/// The most rows one rendered anchor may carry after every plugin's rows merge.
const MAX_ROWS: usize = 512;

/// How many call members one anchor may draw under its row.
const MAX_PEOPLE: usize = 64;

/// One injected row: the kind it stands for, optional label/channel/badge, plus
/// any call members drawn under it.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Row {
   kind:       Kind,
   label:      Option<String>,
   channel_id: Option<u64>,
   badge:      Badge,
   show_count: bool,
   people:     Vec<Person>,
}

/// One call member row, with the avatar the plugin resolved from the cache.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Person {
   user:   u64,
   name:   String,
   avatar: Option<String>,
}

#[derive(Clone, Default, Eq, PartialEq)]
struct Rows {
   before:   Vec<Row>,
   after:    Vec<Row>,
   fallback: Vec<u64>,
}

impl Rows {
   const fn len(&self) -> usize {
      self.before.len() + self.after.len()
   }

   const fn is_empty(&self) -> bool {
      self.before.is_empty() && self.after.is_empty()
   }

   /// Drops rows past [`MAX_ROWS`], keeping `before` ahead of `after`.
   fn cap(&mut self) {
      self.before.truncate(MAX_ROWS);
      self.after.truncate(MAX_ROWS - self.before.len());
   }

   fn height(&self, metrics: Metrics) -> u32 {
      self
         .before
         .iter()
         .chain(&self.after)
         .map(|row| row.height(metrics))
         .sum()
   }
}

impl Row {
   /// One row plus the call members it carries under it, each taking the row's
   /// own measured sample.
   fn height(&self, metrics: Metrics) -> u32 {
      let count = u32::try_from(self.people.len().saturating_add(1)).unwrap_or(u32::MAX);
      metrics.kinds[self.kind as usize].saturating_mul(count)
   }
}

#[derive(Clone, Copy)]
struct Metrics {
   anchor: u32,
   kinds:  [u32; Kind::COUNT],
}

type Anchors = BTreeMap<u64, Rows>;

struct MeasuredRows {
   rows:    Rows,
   metrics: Metrics,
}

#[derive(Default)]
struct Registry {
   plugins:        BTreeMap<String, Anchors>,
   rows:           Anchors,
   measured:       BTreeMap<u64, Arc<MeasuredRows>>,
   last_visible:   BTreeMap<u64, Kind>,
   channel_owners: BTreeMap<u64, String>,
}

static REGISTRY: Mutex<Option<Registry>> = Mutex::new(None);
static READY: AtomicBool = AtomicBool::new(false);
static SIZED: AtomicBool = AtomicBool::new(false);
static WRAPPED: AtomicBool = AtomicBool::new(false);

#[repr(C)]
struct HeightEntry {
   _key:     u64,
   tag:      u64,
   quarters: u32,
   _flags:   u16,
}

#[repr(C)]
struct HeightVector {
   capacity: usize,
   entries:  *mut HeightEntry,
   len:      usize,
}

#[repr(C)]
struct ChannelRecords {
   _capacity: usize,
   data:      *const u8,
   len:       usize,
}

#[repr(C)]
struct HeightInput {
   _keys:     *const u64,
   _keys_end: *const u64,
   items:     *const u8,
   items_end: *const u8,
   start:     usize,
   end:       usize,
   channels:  *const ChannelRecords,
}

/// Rust `Vec<f32>` returned by `collect` on 2.0.101652+.
#[repr(C)]
struct HeightVecF32 {
   capacity: usize,
   ptr:      *mut f32,
   len:      usize,
}

/// Iterator state handed to `collect` on 2.0.101652+.
#[repr(C)]
struct CollectInputF32 {
   items:        *const u8,
   items_end:    *const u8,
   _keys:        *const u64,
   _keys_end:    *const u64,
   start:        usize,
   end:          usize,
   channels:     *const u8,
   channels_len: usize,
}

struct Heights {
   located:          channel::ChannelListHeights,
   collect_quarters: Option<CollectQuarters>,
   collect_f32:      Option<CollectF32>,
   item_height:      Option<ItemHeightFn>,
   row_size:         RowSize,
}

static HEIGHTS: OnceLock<Heights> = OnceLock::new();
static BUILDER_DIV: OnceLock<RenderDiv> = OnceLock::new();
static BUILDER_ANY: OnceLock<RenderAny> = OnceLock::new();
static CONVERTER: OnceLock<Convert> = OnceLock::new();

thread_local! {
   static BUILDING: Cell<bool> = const { Cell::new(false) };
   static ROW: Cell<u64> = const { Cell::new(0) };
   static IN_COLLECT: Cell<bool> = const { Cell::new(false) };
}

pub fn capturing() -> bool {
   BUILDING.get()
}

pub fn record(channel: u64) {
   ROW.set(channel);
}

pub fn install(image: &Image<'static>, ix: &crate::located::LazyIndex<'_>) {
   if !gpui::supports_accessories() {
      log::warn!("channel sidebar rows: this GPUI build has no accessories");
      return;
   }
   if !gpui::supports_push_any() {
      log::warn!("channel sidebar rows: this GPUI build cannot push AnyElement");
      return;
   }
   let Some(into_any) = gpui::div_into_any_addr() else {
      log::warn!("channel sidebar rows: Div::into_any is not located");
      return;
   };
   let heights = match crate::located::get("channel::channel_list_heights", || {
      channel::channel_list_heights(ix)
   }) {
      Ok(heights) => heights,
      Err(err) => {
         log::warn!("channel sidebar rows: {err}");
         return;
      },
   };
   let found = match crate::located::get("channel::channel_row_conversions", || {
      let row = crate::located::get("channel::channel_row", || channel::channel_row(ix))?;
      channel::channel_row_conversions(ix, &row, into_any)
   }) {
      Ok(found) => found,
      Err(err) => {
         log::warn!("channel sidebar rows: {err}");
         return;
      },
   };

   if found.returns_any {
      // SAFETY: the locator matched `ChannelRowView::render` returning `AnyElement`.
      let _ = BUILDER_ANY.set(unsafe { std::mem::transmute::<usize, RenderAny>(found.render) });
   } else {
      // SAFETY: the locator matched the row builder and the following `Div::into_any` call.
      let _ = BUILDER_DIV.set(unsafe { std::mem::transmute::<usize, RenderDiv>(found.render) });
      let _ = CONVERTER.set(unsafe { std::mem::transmute::<usize, Convert>(into_any) });
   }

   let item_height = heights.item_height.and_then(|addr| {
      // SAFETY: runs before Discord's threads; forwards all 6 Win64 args and returns f32.
      unsafe {
         crate::hook::<ItemHeightFn>(
            image,
            addr,
            item_height_detour as *const () as usize,
            "channel sidebar item height",
         )
      }
   });

   // SAFETY: the locator matched the native height vector collector and row size call.
   let _ = HEIGHTS.set(unsafe {
      Heights {
         located: heights,
         collect_quarters: (heights.kind == HeightKind::Quarters)
            .then(|| std::mem::transmute::<usize, CollectQuarters>(heights.collect)),
         collect_f32: (heights.kind == HeightKind::PixelsF32)
            .then(|| std::mem::transmute::<usize, CollectF32>(heights.collect)),
         item_height,
         row_size: std::mem::transmute::<usize, RowSize>(heights.row_size),
      }
   });

   let abi = Abi::of(image);
   let model = heights.row_model.island(abi.arg(1));
   let mut undo = Vec::new();
   if let Err(err) = install_hooks(image, &found, &heights, &model, &mut undo) {
      for (site, bytes) in undo.into_iter().rev() {
         // SAFETY: these are the bytes this install replaced at `site`.
         if let Err(err) = unsafe { image.write_code(site, &bytes) } {
            log::error!("channel sidebar rows: could not restore {site:#x}: {err}");
         }
      }
      log::warn!("channel sidebar rows: {err}");
      return;
   }
   READY.store(true, Ordering::Release);
   log::info!(
      "channel sidebar rows: installed ({:?}, returns_any={}, item_height={})",
      heights.kind,
      found.returns_any,
      item_height.is_some()
   );
}

fn install_hooks(
   image: &Image<'static>,
   found: &channel::ChannelRowConversions,
   heights: &channel::ChannelListHeights,
   model: &[u8],
   undo: &mut Vec<(usize, Vec<u8>)>,
) -> Result<(), phoenix_hook::Error> {
   for &(render, convert) in &found.sites {
      if found.returns_any {
         // SAFETY: installed before Phoenix renders; returns `AnyElement` directly.
         patch(image, undo, render, &[], build_and_wrap_any as *const () as usize)?;
      } else {
         // SAFETY: installed before Phoenix renders, with the original call signatures.
         patch(image, undo, convert, &[], convert_row as *const () as usize)?;
         patch(image, undo, render, &[], build_row_div as *const () as usize)?;
      }
   }
   let collect_detour = match heights.kind {
      HeightKind::Quarters => collect_heights_quarters as *const () as usize,
      HeightKind::PixelsF32 => collect_heights_f32 as *const () as usize,
   };
   // SAFETY: forwards the native call's argument and return storage unchanged.
   patch(image, undo, heights.collect_site, &[], collect_detour)?;
   // SAFETY: the locator checked the register holding the model and the one-argument height call.
   patch(
      image,
      undo,
      heights.row_size_site,
      model,
      rendered_row_size as *const () as usize,
   )?;
   Ok(())
}

/// Points one call at `detour`, recording the bytes it held so a later failure
/// can restore every site this install touched.
fn patch(
   image: &Image<'static>,
   undo: &mut Vec<(usize, Vec<u8>)>,
   site: usize,
   prefix: &[u8],
   detour: usize,
) -> Result<(), phoenix_hook::Error> {
   let original = image
      .read(site, 6)
      .or_else(|| image.read(site, 5))
      .map(<[u8]>::to_vec);
   // SAFETY: forwarded from `install`, which runs before Phoenix calls these sites.
   unsafe { image.hook_call(site, prefix, detour)? };
   if let Some(bytes) = original {
      undo.push((site, bytes));
   }
   Ok(())
}

/// Dispatches a press on an injected hidden channel row off the GPUI thread.
pub fn press_row(channel_id: u64) {
   static WORKER: OnceLock<mpsc::Sender<u64>> = OnceLock::new();
   let worker = WORKER.get_or_init(|| {
      let (tx, rx) = mpsc::channel::<u64>();
      let _ = std::thread::Builder::new()
         .name("sunbird-sidebar-press".to_owned())
         .spawn(move || {
            while let Ok(id) = rx.recv() {
               let owner = REGISTRY
                  .lock()
                  .unwrap_or_else(PoisonError::into_inner)
                  .as_ref()
                  .and_then(|reg| reg.channel_owners.get(&id).cloned());
               let Some(owner) = owner else {
                  continue;
               };
               if let Some(engine) = phoenix_runtime::engine() {
                  engine.with(|ctx| {
                     let Some(registry) = ctx.userdata::<Desktop<'_>>() else {
                        return;
                     };
                     let callback = registry.sidebar_row_press.borrow().get(&owner).cloned();
                     drop(registry);
                     let Some(callback) = callback else {
                        return;
                     };
                     restart_budget(&ctx);
                     if let Err(err) = callback.call::<_, Value<'_>>((id.to_string(),)).catch(&ctx)
                     {
                        log::error!("[{owner}] setChannelSidebarRows onPress: {err}");
                     }
                  });
               }
            }
         });
      tx
   });
   let _ = worker.send(channel_id);
}

/// The call members one row draws under it, from the row's `participants` array
/// of `{ userId, name, avatar? }`.
fn people_of<'js>(ctx: &Ctx<'js>, plugin: &str, entry: &Object<'js>) -> rquickjs::Result<Vec<Person>> {
   let Some(list) = entry.get::<_, Option<Array<'js>>>("participants")? else {
      return Ok(Vec::new());
   };
   let mut people = Vec::new();
   for item in list.iter::<Object<'js>>() {
      let Ok(person) = item else {
         continue;
      };
      let user = person
         .get::<_, String>("userId")?
         .parse::<u64>()
         .ok()
         .filter(|&id| id >= crate::members::MIN_SNOWFLAKE)
         .ok_or_else(|| Exception::throw_type(ctx, "invalid channel row participant"))?;
      let name = person.get::<_, Option<String>>("name")?.unwrap_or_default();
      let avatar = person
         .get::<_, Option<String>>("avatar")?
         .filter(|url| web_url(url) && image_allowed(ctx, plugin, url));
      people.push(Person { user, name, avatar });
      if people.len() == MAX_PEOPLE {
         break;
      }
   }
   Ok(people)
}

fn kind_of(ctx: &Ctx<'_>, kind: &str) -> rquickjs::Result<Kind> {
   match kind {
      "text" => Ok(Kind::Text),
      "voice" => Ok(Kind::Voice),
      "stage" => Ok(Kind::Stage),
      "announcement" => Ok(Kind::Announcement),
      "forum" => Ok(Kind::Forum),
      "media" => Ok(Kind::Media),
      "category" => Ok(Kind::Category),
      _ => Err(Exception::throw_type(ctx, "invalid channel row type")),
   }
}

fn badge_of(value: Option<String>) -> Badge {
   match value.as_deref() {
      Some("hidden") => Badge::Hidden,
      Some("none") => Badge::None,
      _ => Badge::Lock,
   }
}

/// The rows under `key`, accepting `{ kind, label?, channelId?, badge?, participants? }`
/// objects and plain kind strings.
fn rows_of<'js>(
   ctx: &Ctx<'js>,
   plugin: &str,
   entry: &Object<'js>,
   key: &str,
) -> rquickjs::Result<Vec<Row>> {
   let Some(list) = entry.get::<_, Option<Array<'js>>>(key)? else {
      return Ok(Vec::new());
   };
   let mut rows = Vec::new();
   for item in list.iter::<Value<'js>>() {
      let item = item?;
      let row = if let Some(kind) = item.as_string() {
         Row {
            kind:       kind_of(ctx, &kind.to_string()?)?,
            label:      None,
            channel_id: None,
            badge:      Badge::Lock,
            show_count: true,
            people:     Vec::new(),
         }
      } else if let Some(obj) = item.into_object() {
         let kind = kind_of(ctx, &obj.get::<_, String>("kind")?)?;
         let label = obj
            .get::<_, Option<String>>("label")?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
         let channel_id = obj
            .get::<_, Option<String>>("channelId")?
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&id| id >= crate::members::MIN_SNOWFLAKE);
         let badge = badge_of(obj.get::<_, Option<String>>("badge")?);
         let show_count = obj.get::<_, Option<bool>>("showCount")?.unwrap_or(true);
         let people = people_of(ctx, plugin, &obj)?;
         Row {
            kind,
            label,
            channel_id,
            badge,
            show_count,
            people,
         }
      } else {
         return Err(Exception::throw_type(ctx, "invalid channel row"));
      };
      rows.push(row);
   }
   Ok(rows)
}

pub fn install_api<'js>(ctx: &Ctx<'js>, ui: &Object<'js>, owner: &str) -> rquickjs::Result<()> {
   let owner = owner.to_owned();
   ui.set(
      "setChannelSidebarRows",
      Function::new(
         ctx.clone(),
         move |ctx: Ctx<'js>, input: Vec<Object<'js>>, on_press: Opt<Function<'js>>| {
            if let Some(desktop) = ctx.userdata::<Desktop<'js>>() {
               let mut map = desktop.sidebar_row_press.borrow_mut();
               if let Some(cb) = on_press.0 {
                  map.insert(owner.clone(), cb);
               }
            }
            if !READY.load(Ordering::Acquire) {
               return Ok(());
            }
            let mut anchors = Anchors::new();
            if input.len() > 32_768 {
               return Err(Exception::throw_type(&ctx, "too many channel row anchors"));
            }
            for entry in input {
               let id = entry
                  .get::<_, String>("channelId")?
                  .parse::<u64>()
                  .ok()
                  .filter(|&id| id >= crate::members::MIN_SNOWFLAKE)
                  .ok_or_else(|| Exception::throw_type(&ctx, "invalid channel row anchor"))?;
               let fallback = entry
                  .get::<_, Option<Vec<String>>>("fallbackChannelIds")?
                  .unwrap_or_default()
                  .into_iter()
                  .take(16)
                  .filter_map(|value| value.parse::<u64>().ok())
                  .filter(|&candidate| candidate >= crate::members::MIN_SNOWFLAKE && candidate != id)
                  .collect();
               let mut before = rows_of(&ctx, &owner, &entry, "before")?;
               let mut after = rows_of(&ctx, &owner, &entry, "after")?;
               let mut people = people_of(&ctx, &owner, &entry)?;
               for rows in [&mut before, &mut after] {
                  for row in rows.iter_mut() {
                     if people.is_empty() {
                        break;
                     }
                     if row.people.is_empty() && matches!(row.kind, Kind::Voice | Kind::Stage) {
                        row.people = std::mem::take(&mut people);
                     }
                  }
               }
               let rows = Rows {
                  before,
                  after,
                  fallback,
               };
               if rows.len() > MAX_ROWS {
                  return Err(Exception::throw_type(
                     &ctx,
                     &format!("channel {id} has {} rows, more than {MAX_ROWS}", rows.len()),
                  ));
               }
               if !rows.is_empty() {
                  anchors.insert(id, rows);
               }
            }
            replace_rows(&owner, anchors);
            Ok::<(), rquickjs::Error>(())
         },
      )?,
   )
}

/// Replaces `owner`'s rows with the ones a wasm plugin sent.
pub fn publish(owner: &str, anchors: &[phoenix_runtime::SidebarAnchor]) {
   if !READY.load(Ordering::Acquire) {
      return;
   }
   let mut converted = Anchors::new();
   for anchor in anchors.iter().take(32_768) {
      if anchor.channel < crate::members::MIN_SNOWFLAKE {
         continue;
      }
      let mut rows = Rows {
         before:   anchor.before.iter().map(row_of).collect(),
         after:    anchor.after.iter().map(row_of).collect(),
         fallback: anchor
            .fallback
            .iter()
            .copied()
            .take(16)
            .filter(|&id| id >= crate::members::MIN_SNOWFLAKE && id != anchor.channel)
            .collect(),
      };
      rows.cap();
      if !rows.is_empty() {
         converted.insert(anchor.channel, rows);
      }
   }
   replace_rows(owner, converted);
}

fn row_of(row: &phoenix_runtime::SidebarRow) -> Row {
   Row {
      kind:       match row.kind {
         phoenix_runtime::SidebarKind::Text => Kind::Text,
         phoenix_runtime::SidebarKind::Voice => Kind::Voice,
         phoenix_runtime::SidebarKind::Stage => Kind::Stage,
         phoenix_runtime::SidebarKind::Announcement => Kind::Announcement,
         phoenix_runtime::SidebarKind::Forum => Kind::Forum,
         phoenix_runtime::SidebarKind::Media => Kind::Media,
         phoenix_runtime::SidebarKind::Category => Kind::Category,
      },
      label:      None,
      channel_id: None,
      badge:      Badge::Lock,
      show_count: true,
      people:     row
         .participants
         .iter()
         .take(MAX_PEOPLE)
         .map(|person| Person {
            user:   person.user,
            name:   person.name.clone(),
            avatar: person.avatar.clone(),
         })
         .collect(),
   }
}

pub fn unload(owner: &str) {
   replace_rows(owner, Anchors::new());
}

fn replace_rows(owner: &str, anchors: Anchors) {
   let mut guard = REGISTRY.lock().unwrap_or_else(PoisonError::into_inner);
   let registry = guard.get_or_insert_with(Registry::default);
   if registry.plugins.get(owner) == Some(&anchors)
      || (anchors.is_empty() && !registry.plugins.contains_key(owner))
   {
      return;
   }
   if anchors.is_empty() {
      registry.plugins.remove(owner);
   } else {
      registry.plugins.insert(owner.to_owned(), anchors);
   }
   let mut merged = Anchors::new();
   let mut channel_owners = BTreeMap::new();
   for (plugin, anchors) in &registry.plugins {
      for (&id, add) in anchors {
         let rows = merged.entry(id).or_default();
         for row in add.before.iter().chain(&add.after) {
            if let Some(cid) = row.channel_id {
               channel_owners.insert(cid, plugin.clone());
            }
         }
         rows.before.extend(add.before.iter().cloned());
         rows.after.extend(add.after.iter().cloned());
         rows.fallback.extend(&add.fallback);
      }
   }
   registry.rows = merged;
   registry.channel_owners = channel_owners;
   if registry.rows.is_empty() {
      registry.measured.clear();
   } else if !registry.last_visible.is_empty() {
      let resolved = resolve_owners(&registry.plugins, &registry.last_visible);
      let mut updated = BTreeMap::new();
      for (&id, old) in &registry.measured {
         if let Some(rows) = resolved.get(&id) {
            updated.insert(
               id,
               Arc::new(MeasuredRows {
                  rows:    rows.clone(),
                  metrics: old.metrics,
               }),
            );
         }
      }
      registry.measured = updated;
   } else {
      let mut keep = BTreeSet::new();
      for (&id, rows) in &registry.rows {
         keep.insert(id);
         keep.extend(rows.fallback.iter().copied());
      }
      registry.measured.retain(|id, _| keep.contains(id));
   }
   drop(guard);
   crate::channels::redraw_soon();
}

fn has_measured_rows() -> bool {
   REGISTRY
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .as_ref()
      .is_some_and(|registry| !registry.measured.is_empty())
}

fn measured_rows(id: u64) -> Option<Arc<MeasuredRows>> {
   let guard = REGISTRY.lock().unwrap_or_else(PoisonError::into_inner);
   guard.as_ref()?.measured.get(&id).map(Arc::clone)
}

fn resolve_rows(rows: &Anchors, visible: &BTreeMap<u64, Kind>) -> Anchors {
   let mut resolved = Anchors::new();
   for (&id, rows) in rows {
      let anchor = std::iter::once(id)
         .chain(rows.fallback.iter().copied())
         .find_map(|candidate| visible.get(&candidate).map(|&kind| (candidate, kind)));
      if let Some((anchor, kind)) = anchor {
         let entry = resolved.entry(anchor).or_default();
         entry.before.extend(rows.before.iter().cloned());
         // Native participant rows follow the voice or stage header as separate list items.
         if matches!(kind, Kind::Voice | Kind::Stage) {
            entry.before.extend(rows.after.iter().cloned());
         } else {
            entry.after.extend(rows.after.iter().cloned());
         }
      }
   }
   resolved
}

fn resolve_owners(plugins: &BTreeMap<String, Anchors>, visible: &BTreeMap<u64, Kind>) -> Anchors {
   let mut resolved = Anchors::new();
   for anchors in plugins.values() {
      for (id, rows) in resolve_rows(anchors, visible) {
         let entry = resolved.entry(id).or_default();
         entry.before.extend(rows.before.iter().cloned());
         entry.after.extend(rows.after.iter().cloned());
      }
   }
   for rows in resolved.values_mut() {
      rows.cap();
   }
   resolved
}

unsafe extern "C" fn collect_heights_quarters(
   out: *mut HeightVector,
   input: *const HeightInput,
) -> *mut HeightVector {
   let heights = HEIGHTS.wait();
   let Some(collect) = heights.collect_quarters else {
      return out;
   };
   let result = unsafe { collect(out, input) };
   if result == out && !out.is_null() && !input.is_null() {
      unsafe { add_row_heights_quarters(&heights.located, &mut *out, &*input) };
   }
   result
}

#[expect(
   clippy::significant_drop_tightening,
   reason = "the registry stays borrowed for the whole collection"
)]
unsafe fn add_row_heights_quarters(
   found: &channel::ChannelListHeights,
   out: &mut HeightVector,
   input: &HeightInput,
) {
   let mut guard = REGISTRY.lock().unwrap_or_else(PoisonError::into_inner);
   let Some(registry) = guard.as_mut().filter(|registry| !registry.rows.is_empty()) else {
      return;
   };
   let item_bytes = input.items_end.addr().saturating_sub(input.items.addr());
   if input.items.is_null()
      || input.channels.is_null()
      || out.entries.is_null()
      || out.len == 0
      || out.len > out.capacity
      || input.end > 65_536
      || input.end > item_bytes / 24
      || input.end.checked_sub(input.start) != Some(out.len)
   {
      return;
   }
   let channels = unsafe { &*input.channels };
   let entries = unsafe { std::slice::from_raw_parts_mut(out.entries, out.len) };
   let mut samples = [None; Kind::COUNT];
   let mut channels_by_index = Vec::new();
   let mut visible = BTreeMap::new();
   for (index, entry) in entries.iter().enumerate() {
      let item = unsafe { input.items.add((input.start + index) * 24) };
      let kind = if unsafe { item.read() } == found.category_tag {
         Kind::Category
      } else if let Some((id, kind)) =
         unsafe { item_channel(found, channels.data, channels.len, item) }
      {
         visible.insert(id, kind);
         channels_by_index.push((index, id));
         kind
      } else {
         continue;
      };
      if entry.tag == 0 && (1..=512).contains(&entry.quarters) {
         let sample = &mut samples[kind as usize];
         *sample = Some(sample.map_or(entry.quarters, |old: u32| old.min(entry.quarters)));
      }
   }
   let resolved = resolve_owners(&registry.plugins, &visible);
   registry.last_visible = visible;
   for (index, id) in channels_by_index {
      if let Some(rows) = resolved.get(&id)
         && let Some(metrics) = reserve_height_quarters(&mut entries[index], rows, samples)
      {
         registry.measured.insert(
            id,
            Arc::new(MeasuredRows {
               rows: rows.clone(),
               metrics,
            }),
         );
         if !SIZED.swap(true, Ordering::Relaxed) {
            log::info!("channel sidebar rows: sized rows during native list collection");
         }
      } else {
         registry.measured.remove(&id);
      }
   }
}

unsafe extern "C" fn collect_heights_f32(
   out: *mut HeightVecF32,
   input: *const CollectInputF32,
) -> *mut HeightVecF32 {
   let heights = HEIGHTS.wait();
   let Some(collect) = heights.collect_f32 else {
      return out;
   };
   let prev = IN_COLLECT.replace(true);
   let result = unsafe { collect(out, input) };
   IN_COLLECT.set(prev);
   if result == out && !out.is_null() && !input.is_null() {
      let _ = std::panic::catch_unwind(|| unsafe {
         add_row_heights_f32(&heights.located, &mut *out, &*input);
      });
   }
   result
}

#[expect(
   clippy::significant_drop_tightening,
   clippy::cast_possible_truncation,
   clippy::cast_sign_loss,
   clippy::cast_precision_loss,
   reason = "the registry stays borrowed for the whole collection and heights stay within 1..=512 px"
)]
unsafe fn add_row_heights_f32(
   found: &channel::ChannelListHeights,
   out: &mut HeightVecF32,
   input: &CollectInputF32,
) {
   let mut guard = REGISTRY.lock().unwrap_or_else(PoisonError::into_inner);
   let Some(registry) = guard.as_mut().filter(|registry| !registry.rows.is_empty()) else {
      return;
   };
   let item_bytes = input.items_end.addr().saturating_sub(input.items.addr());
   if input.items.is_null()
      || input.channels.is_null()
      || out.ptr.is_null()
      || out.len == 0
      || out.len > out.capacity
      || input.end > 65_536
      || input.channels_len > 65_536
      || input.end > item_bytes / 24
      || input.end.checked_sub(input.start) != Some(out.len)
   {
      return;
   }
   let entries = unsafe { std::slice::from_raw_parts_mut(out.ptr, out.len) };
   let mut samples: [Option<u32>; Kind::COUNT] = [None; Kind::COUNT];
   let mut channels_by_index = Vec::new();
   let mut visible = BTreeMap::new();
   for (index, &px) in entries.iter().enumerate() {
      let item = unsafe { input.items.add((input.start + index) * 24) };
      let kind = if unsafe { item.read() } == found.category_tag {
         Kind::Category
      } else if let Some((id, kind)) =
         unsafe { item_channel(found, input.channels, input.channels_len, item) }
      {
         visible.insert(id, kind);
         channels_by_index.push((index, id));
         kind
      } else {
         continue;
      };
      if px.is_finite() && (1.0..=512.0).contains(&px) {
         let quarters = (px * 4.0).round() as u32;
         if quarters > 0 {
            let sample = &mut samples[kind as usize];
            *sample = Some(sample.map_or(quarters, |old| old.min(quarters)));
         }
      }
   }
   let resolved = resolve_owners(&registry.plugins, &visible);
   registry.last_visible = visible;
   for (index, id) in channels_by_index {
      if let Some(rows) = resolved.get(&id)
         && let Some(metrics) = reserve_height_f32(&mut entries[index], rows, samples)
      {
         registry.measured.insert(
            id,
            Arc::new(MeasuredRows {
               rows: rows.clone(),
               metrics,
            }),
         );
         if !SIZED.swap(true, Ordering::Relaxed) {
            log::info!("channel sidebar rows: sized rows during native f32 list collection");
         }
      } else {
         registry.measured.remove(&id);
      }
   }
}

fn reserve_height_quarters(
   entry: &mut HeightEntry,
   rows: &Rows,
   samples: [Option<u32>; Kind::COUNT],
) -> Option<Metrics> {
   if entry.tag != 0 || !(1..=512).contains(&entry.quarters) {
      return None;
   }
   let metrics = Metrics {
      anchor: entry.quarters,
      kinds:  sidebar_kinds().map(|kind| {
         samples[kind as usize]
            .or_else(|| samples[kind.fallback() as usize])
            .unwrap_or(entry.quarters)
      }),
   };
   entry.quarters = entry.quarters.checked_add(rows.height(metrics))?;
   Some(metrics)
}

#[expect(
   clippy::cast_possible_truncation,
   clippy::cast_sign_loss,
   clippy::cast_precision_loss,
   reason = "heights stay within 1..=512 px"
)]
fn reserve_height_f32(
   entry: &mut f32,
   rows: &Rows,
   samples: [Option<u32>; Kind::COUNT],
) -> Option<Metrics> {
   if !entry.is_finite() || !(1.0..=512.0).contains(entry) {
      return None;
   }
   let anchor = (*entry * 4.0).round() as u32;
   if anchor == 0 {
      return None;
   }
   let metrics = Metrics {
      anchor,
      kinds: sidebar_kinds().map(|kind| {
         samples[kind as usize]
            .or_else(|| samples[kind.fallback() as usize])
            .unwrap_or(anchor)
      }),
   };
   let extra = rows.height(metrics);
   *entry += extra as f32 / 4.0;
   Some(metrics)
}

const unsafe fn item_channel(
   found: &channel::ChannelListHeights,
   channels: *const u8,
   count: usize,
   item: *const u8,
) -> Option<(u64, Kind)> {
   if item.is_null() || channels.is_null() || count > 65_536 {
      return None;
   }
   unsafe {
      if !matches!(item.read(), 5 | 6) {
         return None;
      }
      let index = item.add(8).cast::<usize>().read_unaligned();
      if index >= count {
         return None;
      }
      let record = channels.add(index * 216);
      let id = record.add(found.channel_id).cast::<u64>().read_unaligned();
      let ty = record.add(found.channel_type).cast::<u16>().read_unaligned();
      Some((id, Kind::from_channel_type(ty)))
   }
}

#[expect(
   clippy::cast_precision_loss,
   reason = "row heights stay far below f32's exact integer range"
)]
unsafe extern "C" fn item_height_detour(
   item: *const u8,
   channels: *const u8,
   channels_len: usize,
   a3: usize,
   s0: usize,
   s1: f32,
) -> f32 {
   let heights = HEIGHTS.wait();
   let Some(orig) = heights.item_height else {
      return 0.0;
   };
   let original = unsafe { orig(item, channels, channels_len, a3, s0, s1) };
   if IN_COLLECT.get() || !has_measured_rows() {
      return original;
   }
   let extra = unsafe { item_channel(&heights.located, channels, channels_len, item) }
      .and_then(|(id, _)| measured_rows(id))
      .map_or(0, |entry| entry.rows.height(entry.metrics));
   original + extra as f32 / 4.0
}

#[expect(
   clippy::cast_precision_loss,
   reason = "row heights stay far below f32's exact integer range"
)]
unsafe extern "C" fn rendered_row_size(item: *const u8, model: *const u8) -> f32 {
   let heights = HEIGHTS.wait();
   let original = unsafe { (heights.row_size)(item) };
   if model.is_null() || !has_measured_rows() {
      return original;
   }
   let found = &heights.located;
   let (channels, count) = unsafe {
      (
         model.add(found.channels).cast::<*const u8>().read_unaligned(),
         model.add(found.channels + 8).cast::<usize>().read_unaligned(),
      )
   };
   let extra = unsafe { item_channel(found, channels, count, item) }
      .and_then(|(id, _)| measured_rows(id))
      .map_or(0, |entry| entry.rows.height(entry.metrics));
   original + extra as f32 / 4.0
}

unsafe extern "C" fn build_and_wrap_any(
   out: *mut RawAnyElement,
   inputs: *mut c_void,
   window: *mut c_void,
   context: *mut c_void,
) -> *mut RawAnyElement {
   ROW.set(0);
   let prev = BUILDING.replace(has_measured_rows());
   let element = unsafe { BUILDER_ANY.wait()(out, inputs, window, context) };
   BUILDING.set(prev);
   let channel = ROW.replace(0);
   if channel != 0
      && !element.is_null()
      && let Some(entry) = measured_rows(channel)
   {
      let app = if context.is_null() {
         ptr::null_mut()
      } else {
         // SAFETY: GPUI's `Context<T>` holds `*mut App` at offset 0.
         unsafe { *context.cast::<*mut c_void>() }
      };
      let _ = std::panic::catch_unwind(|| {
         gpui::with_app(app, || wrap_element(element, channel, &entry));
      });
   }
   element
}

unsafe extern "C" fn build_row_div(
   out: *mut RawDiv,
   inputs: *mut c_void,
   window: *mut c_void,
   context: *mut c_void,
) -> *mut RawDiv {
   ROW.set(0);
   let prev = BUILDING.replace(has_measured_rows());
   let built = unsafe { BUILDER_DIV.wait()(out, inputs, window, context) };
   BUILDING.set(prev);
   built
}

unsafe extern "C" fn convert_row(out: *mut RawAnyElement, div: *mut RawDiv) -> *mut RawAnyElement {
   let element = unsafe { CONVERTER.wait()(out, div) };
   let channel = ROW.replace(0);
   if channel != 0
      && !element.is_null()
      && let Some(entry) = measured_rows(channel)
   {
      let _ = std::panic::catch_unwind(|| wrap_element(element, channel, &entry));
   }
   element
}

#[expect(
   clippy::cast_precision_loss,
   reason = "row heights stay far below f32's exact integer range"
)]
fn wrap_element(element: *mut RawAnyElement, channel: u64, entry: &MeasuredRows) {
   let rows = &entry.rows;
   let metrics = entry.metrics;
   let mut rendered: Vec<gpui::RowRender> = Vec::new();
   let mut before = 0;
   for row in &rows.before {
      rendered.push(gpui::RowRender {
         pieces:   channel_pieces(row),
         trailing: trailing_pieces(row),
         avatar:   None,
         user:     None,
         channel:  row.channel_id,
         category: row.kind == Kind::Category,
         height:   row_height(row, metrics),
      });
      before += 1;
      for person in &row.people {
         rendered.push(gpui::RowRender {
            pieces:   person_pieces(person),
            trailing: Vec::new(),
            avatar:   person.avatar.clone(),
            user:     Some(person.user),
            channel:  None,
            category: false,
            height:   row_height(row, metrics),
         });
      }
      before += row.people.len();
   }
   for row in &rows.after {
      rendered.push(gpui::RowRender {
         pieces:   channel_pieces(row),
         trailing: trailing_pieces(row),
         avatar:   None,
         user:     None,
         channel:  row.channel_id,
         category: row.kind == Kind::Category,
         height:   row_height(row, metrics),
      });
      for person in &row.people {
         rendered.push(gpui::RowRender {
            pieces:   person_pieces(person),
            trailing: Vec::new(),
            avatar:   person.avatar.clone(),
            user:     Some(person.user),
            channel:  None,
            category: false,
            height:   row_height(row, metrics),
         });
      }
   }
   if gpui::wrap_with_channel_rows(element, channel, &rendered, before, metrics.anchor as f32 / 4.0) {
      if !WRAPPED.swap(true, Ordering::Relaxed) {
         log::info!("channel sidebar rows: wrapped native row with {} injected row(s)", rendered.len());
      }
   } else if !WRAPPED.swap(true, Ordering::Relaxed) {
      log::warn!("channel sidebar rows: wrap_with_channel_rows returned false");
   }
}

const fn sidebar_kinds() -> [Kind; Kind::COUNT] {
   [
      Kind::Text,
      Kind::Voice,
      Kind::Stage,
      Kind::Announcement,
      Kind::Forum,
      Kind::Media,
      Kind::Category,
   ]
}

#[expect(
   clippy::cast_precision_loss,
   reason = "row heights stay far below f32's exact integer range"
)]
fn row_height(row: &Row, metrics: Metrics) -> f32 {
   metrics.kinds[row.kind as usize] as f32 / 4.0
}

fn channel_pieces(row: &Row) -> Vec<Piece> {
   let color = Some(crate::mana_theme::color_to_argb(
      crate::mana_theme::sunbird_palette().channel_text,
   ));
   let mut pieces = Vec::with_capacity(2);
   if let Some(path) = row.kind.icon() {
      pieces.push(Piece {
         text:  String::new(),
         color,
         icons: vec![Icon {
            frames:   [path].into(),
            frame_ms: 1,
            color,
            uri:      None,
            radius:   0,
         }],
      });
   }
   let label = row.label.as_deref().unwrap_or("No Access");
   pieces.push(Piece {
      text:  label.to_owned(),
      color,
      icons: Vec::new(),
   });
   pieces
}

fn trailing_pieces(row: &Row) -> Vec<Piece> {
   if row.kind == Kind::Category || row.badge == Badge::None {
      return Vec::new();
   }
   let active_voice = !row.people.is_empty();
   let color = if active_voice && row.show_count {
      Some(0xFF23_A55A)
   } else {
      Some(crate::mana_theme::color_to_argb(
         crate::mana_theme::sunbird_palette().channel_text,
      ))
   };
   let mut pieces = Vec::with_capacity(2);
   if active_voice && row.show_count {
      pieces.push(Piece {
         text:  row.people.len().to_string(),
         color,
         icons: Vec::new(),
      });
   }
   let icon = match row.badge {
      Badge::Lock => lock_icon(),
      Badge::Hidden => hidden_eye_icon(),
      Badge::None => None,
   };
   if let Some(mut icon) = icon {
      icon.color = color;
      pieces.push(Piece {
         text:  String::new(),
         color,
         icons: vec![icon],
      });
   }
   pieces
}

fn person_pieces(person: &Person) -> Vec<Piece> {
   let color = Some(crate::mana_theme::color_to_argb(
      crate::mana_theme::sunbird_palette().channel_text,
   ));
   let mut pieces = Vec::with_capacity(2);
   if person.avatar.is_none()
      && let Some(icon) = user_icon()
   {
      pieces.push(Piece {
         text:  String::new(),
         color,
         icons: vec![icon],
      });
   }
   pieces.push(Piece {
      text:  person.name.clone(),
      color,
      icons: Vec::new(),
   });
   pieces
}

fn user_icon() -> Option<Icon> {
   static USER: OnceLock<Option<Icon>> = OnceLock::new();
   USER.get_or_init(|| {
      crate::icons::register(USER_ICON_SVG).map(|path| Icon {
         frames:   [path].into(),
         frame_ms: 1,
         color:    None,
         uri:      None,
         radius:   0,
      })
   })
   .clone()
}

fn lock_icon() -> Option<Icon> {
   static LOCK: OnceLock<Option<Icon>> = OnceLock::new();
   LOCK.get_or_init(|| {
      crate::icons::register(LOCK_ICON_SVG).map(|path| Icon {
         frames:   [path].into(),
         frame_ms: 1,
         color:    None,
         uri:      None,
         radius:   0,
      })
   })
   .clone()
}

fn hidden_eye_icon() -> Option<Icon> {
   static EYE: OnceLock<Option<Icon>> = OnceLock::new();
   EYE.get_or_init(|| {
      crate::icons::register(HIDDEN_EYE_ICON_SVG).map(|path| Icon {
         frames:   [path].into(),
         frame_ms: 1,
         color:    None,
         uri:      None,
         radius:   0,
      })
   })
   .clone()
}

const USER_ICON_SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\"><path fill=\"currentColor\" d=\"M12 12c2.76 0 5-2.24 5-5s-2.24-5-5-5-5 2.24-5 5 2.24 5 5 5zm0 2c-3.34 0-10 1.67-10 5v3h20v-3c0-3.33-6.66-5-10-5z\"/></svg>";

const LOCK_ICON_SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\"><path fill-rule=\"evenodd\" d=\"M17 11V7C17 4.243 14.756 2 12 2C9.242 2 7 4.243 7 7V11C5.897 11 5 11.896 5 13V20C5 21.103 5.897 22 7 22H17C18.103 22 19 21.103 19 20V13C19 11.896 18.103 11 17 11ZM12 18C11.172 18 10.5 17.328 10.5 16.5C10.5 15.672 11.172 15 12 15C12.828 15 13.5 15.672 13.5 16.5C13.5 17.328 12.828 18 12 18ZM15 11H9V7C9 5.346 10.346 4 12 4C13.654 4 15 5.346 15 7V11Z\"/></svg>";

const HIDDEN_EYE_ICON_SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 24 24\"><path fill-rule=\"evenodd\" d=\"m19.8 22.6-4.2-4.15q-.875.275-1.762.413Q12.95 19 12 19q-3.775 0-6.725-2.087Q2.325 14.825 1 11.5q.525-1.325 1.325-2.463Q3.125 7.9 4.15 7L1.4 4.2l1.4-1.4 18.4 18.4ZM12 16q.275 0 .512-.025.238-.025.513-.1l-5.4-5.4q-.075.275-.1.513-.025.237-.025.512 0 1.875 1.312 3.188Q10.125 16 12 16Zm7.3.45-3.175-3.15q.175-.425.275-.862.1-.438.1-.938 0-1.875-1.312-3.188Q13.875 7 12 7q-.5 0-.938.1-.437.1-.862.3L7.65 4.85q1.025-.425 2.1-.638Q10.825 4 12 4q3.775 0 6.725 2.087Q21.675 8.175 23 11.5q-.575 1.475-1.512 2.738Q20.55 15.5 19.3 16.45Zm-4.625-4.6-3-3q.7-.125 1.288.112.587.238 1.012.688.425.45.613 1.038.187.587.087 1.162Z\"/></svg>";

#[cfg(test)]
mod tests {
   use std::collections::BTreeMap;

   use super::{
      Anchors,
      Badge,
      HeightEntry,
      Kind,
      MAX_ROWS,
      Person,
      Row,
      Rows,
      reserve_height_f32,
      reserve_height_quarters,
      resolve_owners,
      resolve_rows,
   };

   fn row(kind: Kind, people: Vec<Person>) -> Row {
      Row {
         kind,
         label: None,
         channel_id: None,
         badge: Badge::Lock,
         show_count: true,
         people,
      }
   }

   fn person(user: u64, name: &str) -> Person {
      Person {
         user,
         name: name.to_owned(),
         avatar: None,
      }
   }

   #[test]
   fn reserves_f32_and_quarter_heights_identically() {
      let rows = Rows {
         before:   vec![row(Kind::Text, Vec::new())],
         after:    vec![row(Kind::Voice, vec![person(1, "a"), person(2, "b")])],
         fallback: vec![],
      };
      let mut samples = [None; Kind::COUNT];
      samples[Kind::Text as usize] = Some(136);
      samples[Kind::Voice as usize] = Some(136);

      let mut px = 34.0_f32;
      let m_f32 = reserve_height_f32(&mut px, &rows, samples).unwrap();
      assert_eq!(px, 34.0 + 34.0 * 4.0);
      assert_eq!(m_f32.anchor, 136);

      let mut entry = HeightEntry {
         _key:     1,
         tag:      0,
         quarters: 136,
         _flags:   0,
      };
      let m_q = reserve_height_quarters(&mut entry, &rows, samples).unwrap();
      assert_eq!(entry.quarters, 136 + 136 * 4);
      assert_eq!(m_q.anchor, 136);
   }

   #[test]
   fn preserves_native_voice_groups_and_caps_rows() {
      let rows = Anchors::from([(
         1,
         Rows {
            before:   vec![row(Kind::Category, Vec::new())],
            after:    vec![row(Kind::Forum, Vec::new())],
            fallback: vec![2],
         },
      )]);
      let resolved = resolve_rows(&rows, &BTreeMap::from([(2, Kind::Stage)]));
      assert_eq!(
         resolved[&2].before.iter().map(|r| r.kind).collect::<Vec<_>>(),
         [Kind::Category, Kind::Forum]
      );
      assert!(resolved[&2].after.is_empty());

      let mut big = Rows {
         before:   vec![row(Kind::Text, Vec::new()); MAX_ROWS],
         after:    vec![row(Kind::Voice, Vec::new()); MAX_ROWS],
         fallback: vec![],
      };
      big.cap();
      assert_eq!(big.len(), MAX_ROWS);

      let plugins = BTreeMap::from([("p".to_owned(), rows)]);
      let merged = resolve_owners(&plugins, &BTreeMap::from([(1, Kind::Text)]));
      assert_eq!(merged[&1].before.len(), 1);
      assert_eq!(merged[&1].after.len(), 1);
   }
}
