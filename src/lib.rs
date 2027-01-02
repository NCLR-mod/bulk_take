//! 长按整叠（bulk_take）：物品格上长按一下，把物品一次一次拿到背包里。
//!
//! 只动可堆叠物品，不碰单件物品：护甲、武器、盾牌这些叠不了的东西完全交给原版。
//! - 容器/背包界面（`inventory`）：补一次原版「左键拿整叠」，走原版菜单点击，整叠一次到手。
//! - 创造模式物品栏（`creative`）：只在物品/搜索页的展示格上长按才补量，按原版创造模式发物品的规矩
//!   （`ServerboundSetCreativeModeSlot`）逐 tick 补量：0.4 秒后开始，每 tick 平均 1.6 个，
//!   约 2 秒一叠；拿满一叠不会停，手一直按着就继续往背包别处堆。每补一次播一次拾取音效。
//!   创造模式里的“生存背包”页和快捷栏是自己的物品，不介入，避免复制或点一下多一件。
//! - 配方书快捷合成：点击配方书里的配方，原版摆好材料后立刻平替原版「Shift 点击成品」取走结果；
//!   普通点击合一份，Shift 点击一次摆满材料后把能合的份数全部合成。
//! `max_stack` 为 1 的物品（工具、武器、护甲等）在任何界面都不记录、不补量，短按长按都和原版一致。
//! 纯客户端，联机安全。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use mod_api::*;

/// 可堆叠物品：按住多少 tick 才算长按、开始补量（20 tick = 1 秒，8 tick ≈ 0.4 秒）。
const HOLD_STACKABLE: u64 = 8;
/// 补量速度：每 tick 加 8 个“五分之一个”，平均每 tick 1.6 个 —— 40 tick（2 秒）凑满 64。
const RATE_STEP: u32 = 8;
const RATE_DIV: u32 = 5;

// The crafting result is not an ordinary storage slot. Every repeated
// action must be a real native result pickup so ingredients, remainder items
// and crafting hooks remain authoritative. A held gesture may transfer a
// whole cursor stack to a real player slot, never drop or manufacture items.
const CRAFT_INTERVAL:u64=1;
const CRAFT_STORE_DELAY:u64=6;
const CRAFT_ACK_TIMEOUT:u64=12;
const CRAFT_BATCH_CAP:u32=64;

#[derive(Clone,Copy,Debug,Eq,PartialEq)]
enum AwaitCraft {
 Take{before:u32,after:u32,sent:u64},
 Store{slot:usize,before:u32,after:u32,carried:u32,sent:u64},
}
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
enum Ack{Complete,Wait,Stop}
fn craft_ack(p:AwaitCraft,cursor:u32,dest:Option<u32>,now:u64)->Ack{
 let (sent,complete,unchanged)=match p{
  AwaitCraft::Take{before,after,sent}=>(sent,cursor==after,cursor==before),
  AwaitCraft::Store{before,after,carried,sent,..}=>(sent,cursor==0&&dest==Some(after),cursor==carried&&dest==Some(before)),
 };
 if complete{Ack::Complete}else if unchanged&&now.saturating_sub(sent)<CRAFT_ACK_TIMEOUT{Ack::Wait}else{Ack::Stop}
}
fn craft_target(kinds:&[MenuSlotKind])->Option<usize>{
 let mut grid=0;let mut result=None;
 for (i,k) in kinds.iter().enumerate(){match k{
  MenuSlotKind::CraftingGrid=>grid+=1,
  MenuSlotKind::Result=>{if result.replace(i).is_some(){return None}},
  _=>{}
 }}
 if matches!(grid,4|9){result}else{None}
}
fn can_take_recipe(cursor:u32,output:u32,cap:u32)->bool{
 output>0&&cursor.checked_add(output).is_some_and(|n|n<=cap)
}
/// Choose a merge only if the entire carried stack fits, otherwise an empty
/// actual player slot. Do not use partial placement, offhand or equipment.
fn storage_destination(slots:&[(usize,u32,Option<u32>)],carried:u32,cap:u32)->Option<(usize,u32)>{
 if carried==0||carried>cap{return None}
 for empty in [false,true]{
  for &(slot,player_index,prior) in slots{
   let Some(prior)=prior else{continue};
   if player_index>=36||(prior==0)!=empty{continue}
   if prior.checked_add(carried).is_some_and(|n|n<=cap){return Some((slot,prior))}
  }
 }
 None
}
struct CraftHold{
 menu:MenuRef,
 result:usize,
 resource:ItemResource,
 output:u32,
 start:u64,
 next:u64,
 blocked_since:Option<u64>,
 pending:Option<AwaitCraft>,
 last_confirmed:Option<u32>,
 automated:bool,
}
static CRAFT_HOLD:Mutex<Option<CraftHold>>=Mutex::new(None);
fn craft_hold_lock()->std::sync::MutexGuard<'static,Option<CraftHold>>{
 CRAFT_HOLD.lock().unwrap_or_else(|e|e.into_inner())
}
fn stack_capacity(host:&dyn ClientHost,stack:&ItemStack)->Option<u32>{
 let key=ComponentId::new("minecraft:max_stack_size")?;
 match ItemResource::of(stack).value(host,&key){
  Some(Tag::Int(n)) if n>0=>Some(n as u32),
  Some(_)=>None,
  None=>host.max_stack_size(stack.item()).filter(|n|*n>0),
 }
}
fn matching_count(stack:Option<ItemStack>,resource:&ItemResource)->Option<u32>{
 match stack{None=>Some(0),Some(s) if resource.matches(&s)=>Some(s.count()),_=>None}
}
fn actual_player_slots(host:&dyn ClientHost,menu:MenuRef,kinds:&[MenuSlotKind],resource:&ItemResource)->Vec<(usize,u32,Option<u32>)>{
 let mut seen=[false;36];let mut out=Vec::new();
 for (slot,kind) in kinds.iter().enumerate(){
  let MenuSlotKind::Player(index)=kind else{continue};
  if *index>=36||seen[*index as usize]{continue}
  seen[*index as usize]=true;
  out.push((slot,*index,menu.slot(host,slot).and_then(|s|matching_count(s,resource))));
 }
 out
}
fn arm_craft(host:&dyn ClientHost,menu:MenuRef,result:usize,stack:&ItemStack,now:u64)->Option<CraftHold>{
 let resource=ItemResource::of(stack);let cursor=matching_count(menu.carried(host)?,&resource)?;
 let cap=stack_capacity(host,stack)?.min(CRAFT_BATCH_CAP);
 if !can_take_recipe(cursor,stack.count(),cap){return None}
 Some(CraftHold{menu,result,resource,output:stack.count(),start:now,next:now,blocked_since:None,pending:None,last_confirmed:None,automated:false})
}
fn poll_craft_hold(host:&mut dyn ClientHost,now:u64,hold:&mut CraftHold)->bool{
 if !screen_is(host,"inventory")||local_menu(host)!=Some(hold.menu){return false}
 let menu=hold.menu;
 let Some(kinds)=menu.slot_kinds(host)else{return false};
 if craft_target(&kinds)!=Some(hold.result){return false}
 let Some(rect)=menu.slot_boxes(host).and_then(|b|b.get(hold.result).copied().flatten())else{return false};
 let [x,y]=host.cursor();if !inside_rect(rect,x,y){return false}
 let Some(carried)=menu.carried(host)else{return false};
 let Some(cursor)=matching_count(carried.clone(),&hold.resource)else{return false};
 if let Some(pending)=hold.pending{
  let dest=match pending{AwaitCraft::Store{slot,..}=>menu.slot(host,slot).and_then(|s|matching_count(s,&hold.resource)),_=>None};
  match craft_ack(pending,cursor,dest,now){
   Ack::Wait=>return true,
   Ack::Stop=>return false,
   Ack::Complete=>{hold.pending=None;hold.last_confirmed=Some(cursor);hold.automated=true;}
  }
 }
 if hold.last_confirmed.is_some_and(|n|n!=cursor){return false}
 if now.saturating_sub(hold.start)<HOLD_STACKABLE||now<hold.next{return true}
 let Some(result)=menu.slot(host,hold.result)else{return false};
 if result.as_ref().is_some_and(|s|!hold.resource.matches(s)||s.count()!=hold.output){return false}
 if let Some(stack)=result.as_ref(){
  let Some(cap)=stack_capacity(host,stack).map(|n|n.min(CRAFT_BATCH_CAP))else{return false};
  if can_take_recipe(cursor,stack.count(),cap){
   hold.blocked_since=None;
   if !menu.click(host,&[MenuClick::Pickup{slot:Some(hold.result),button:MouseButton::Left}]){return false}
   hold.pending=Some(AwaitCraft::Take{before:cursor,after:cursor+stack.count(),sent:now});
   hold.next=now.saturating_add(CRAFT_INTERVAL);
   pickup_sound(host);
   return true
  }
 }else if !hold.automated{return false}
 // Keep holding past a full (or final partial) batch to stow the whole
 // cursor in a verified inventory slot. Releasing during the short pause
 // leaves the batch on the cursor for ordinary long-press behavior.
 let Some(stack)=carried.as_ref()else{return false};
 let Some(cap)=stack_capacity(host,stack)else{return false};
 let blocked=*hold.blocked_since.get_or_insert(now);
 if now.saturating_sub(blocked)<CRAFT_STORE_DELAY{return true}
 let slots=actual_player_slots(host,menu,&kinds,&hold.resource);
 let Some((slot,before))=storage_destination(&slots,cursor,cap)else{return false};
 if !menu.click(host,&[MenuClick::Pickup{slot:Some(slot),button:MouseButton::Left}]){return false}
 hold.pending=Some(AwaitCraft::Store{slot,before,after:before+cursor,carried:cursor,sent:now});
 hold.blocked_since=None;hold.next=now.saturating_add(CRAFT_INTERVAL);
 pickup_sound(host);true
}
fn tick_craft_hold(host:&mut dyn ClientHost,now:u64){
 let Some(mut hold)=craft_hold_lock().take()else{return};
 if poll_craft_hold(host,now,&mut hold){*craft_hold_lock()=Some(hold);}
}

/// 一次按住。
struct Hold {
    /// 容器界面：要取整叠的槽位下标。
    slot: Option<usize>,
    /// 创造模式：锁定的物品（手指挪开也不换）。
    creative: Option<ItemKey>,
    start: u64,
    /// 这次按住要等够多少 tick 才动手。
    hold_ticks: u64,
    /// 这次已经补进去多少个。
    given: u32,
    acc: u32,
}

/// 配方书面板位置（最近一次 `recipe_book_render` 给的 `[x, y, w, h]`，GUI 像素）及当时 tick。
static BOOK_PANEL: Mutex<Option<([f32; 4], u64)>> = Mutex::new(None);
/// 点了配方书里的配方后，等原版把材料摆进合成格再自动取走成品；记录点击时的 tick。
static QUICK_CRAFT: Mutex<Option<u64>> = Mutex::new(None);
static HOLD: Mutex<Option<Hold>> = Mutex::new(None);
static TICKS: AtomicU64 = AtomicU64::new(0);
static SOUND_TICK: AtomicU64 = AtomicU64::new(0);

/// 面板位置多久内算“当前还开着”。
const BOOK_FRESH_TICKS: u64 = 10;
/// 点了配方后最多等多久让材料/成品出现（客户端预测或服务器回包）。
const CRAFT_WAIT_TICKS: u64 = 60;

fn lock() -> std::sync::MutexGuard<'static, Option<Hold>> {
    HOLD.lock().unwrap_or_else(|e| e.into_inner())
}

fn book_lock() -> std::sync::MutexGuard<'static, Option<([f32; 4], u64)>> {
    BOOK_PANEL.lock().unwrap_or_else(|e| e.into_inner())
}

fn craft_lock() -> std::sync::MutexGuard<'static, Option<u64>> {
    QUICK_CRAFT.lock().unwrap_or_else(|e| e.into_inner())
}

fn inside_rect(rect: [f32; 4], x: f32, y: f32) -> bool {
    x >= rect[0] && x < rect[0] + rect[2] && y >= rect[1] && y < rect[1] + rect[3]
}

/// 当前打开的是带合成格的菜单时，返回结果槽位下标（背包 2×2 或工作台 3×3）。
/// 熔炉等只有输出槽、没有合成格的菜单不算。
fn craft_result_slot(host: &dyn ClientHost, menu: MenuRef) -> Option<usize> {
    let kinds = menu.slot_kinds(host)?;
    let mut result = None;
    let mut has_grid = false;
    for (i, kind) in kinds.iter().enumerate() {
        match kind {
            MenuSlotKind::CraftingGrid => has_grid = true,
            MenuSlotKind::Result if result.is_none() => result = Some(i),
            _ => {}
        }
    }
    if has_grid { result } else { None }
}

/// 配方书里的配方点下去后，原版会把材料摆进合成格并算出结果。
/// 结果槽一出现东西就用原版「Shift 点击结果槽」把它取出来：
/// 普通点击摆了一份，取一次；Shift 点击摆满了多份，原版 QuickMove 会连续合到做不动为止。
fn tick_quick_craft(host: &mut dyn ClientHost, now: u64) {
    {
        let mut pending = craft_lock();
        let Some(start) = *pending else { return };
        if now.saturating_sub(start) > CRAFT_WAIT_TICKS {
            *pending = None;
            return;
        }
    }
    if !screen_is(host, "inventory") {
        *craft_lock() = None;
        return;
    }
    let Some(menu) = local_menu(host) else {
        *craft_lock() = None;
        return;
    };
    let Some(result) = craft_result_slot(host, menu) else {
        *craft_lock() = None;
        return;
    };
    let Some(slot) = menu.slot(host, result) else {
        *craft_lock() = None;
        return;
    };
    if slot.is_none() {
        // 原版还在摆放材料 / 服务器回包还没来。
        return;
    }
    // 先结束等待状态，再发这一下 QuickMove，避免下一 tick 重复点。
    *craft_lock() = None;
    if menu.click(host, &[MenuClick::QuickMove { slot: result }]) {
        pickup_sound(host);
    }
}

/// 在槽位方框里找指针落点，返回菜单里的槽位下标。
fn hit(boxes: &[Option<[f32; 4]>], x: f32, y: f32) -> Option<usize> {
    boxes.iter().enumerate().find_map(|(i, b)| {
        let [bx, by, bw, bh] = (*b)?;
        (x >= bx && x < bx + bw && y >= by && y < by + bh).then_some(i)
    })
}

fn local_menu(host: &dyn ClientHost) -> Option<MenuRef> {
    host.local_player()?.container_menu(host)
}

fn screen_is(host: &dyn ClientHost, want: &str) -> bool {
    host.observed_screen_id().is_some_and(|s| s.id == want)
}

/// 创造模式物品/搜索页（不是“生存背包”页）的展示格：5 行 9 列，位于窗口内 x 9..171、y 18..106。
/// 创造界面的 `slots` 在物品页为 45 个展示格 + 9 个快捷栏 = 54，在生存背包页为 41。
fn on_creative_palette(screen: &ScreenView<'_>) -> bool {
    if screen.slots != 54 {
        return false;
    }
    let x = screen.mouse[0] - screen.rect[0];
    let y = screen.mouse[1] - screen.rect[1];
    (8.0..=172.0).contains(&x) && (17.0..=107.0).contains(&y)
}

/// 原版拾取音效（`entity.item.pickup`，音高像原版那样在 1.4~1.9 之间抖一点）。
fn pickup_sound(host: &dyn ClientHost) {
    let n = SOUND_TICK.fetch_add(1, Ordering::Relaxed);
    let pitch = 1.4 + (n % 6) as f32 * 0.1;
    let sound = SoundPlay::ui("minecraft:entity.item.pickup")
        .with_volume(0.2)
        .with_pitch(pitch);
    let _ = host.play_local_sound(&sound, 0);
}

/// 容器/背包界面：把这一格整叠拿到手上。
fn bulk_take(host: &mut dyn ClientHost, slot: usize) {
    let Some(menu) = local_menu(host) else { return };
    let Some(Some(want)) = menu.slot(host, slot) else { return };
    if let Some(c) = menu.carried(host).flatten() {
        let same = want.same_item(&c);
        if same && c.count() >= want.count() {
            return;
        }
        if !same {
            return;
        }
    }
    let sent = menu.click(
        host,
        &[MenuClick::Pickup {
            slot: Some(slot),
            button: MouseButton::Left,
        }],
    );
    if sent {
        pickup_sound(host);
    }
}

#[derive(Default)]
struct BulkTakeMod;

#[mod_api::horizon_mod]
impl Hooks for BulkTakeMod {
    fn screen_mouse_button_pressed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseButtonPressedPreEvent<'_>,
    ) -> Flow {
        // 每次按下都先丢掉上一次没清掉的按住状态，避免旧状态串到下一次点击。
        *lock() = None;
        *craft_hold_lock()=None;
        let now = TICKS.load(Ordering::Relaxed);
        let id = event.screen.id;
        // 配方书快捷合成：抓“左键点在配方书面板上、当前结果槽为空”这一下。
        // 没点到配方（点了搜索框/翻页/材料不足的配方）时结果槽不会出现东西，不会乱合成；
        // 下一次点到别处也会立刻取消等待。
        {
            let mut pending = craft_lock();
            let mut armed = false;
            if id == "inventory" && matches!(event.button, 0) {
                let [mx, my] = event.screen.mouse;
                let rect = {
                    let book = book_lock();
                    book.as_ref().and_then(|&(r, seen)| {
                        (now >= seen && now - seen <= BOOK_FRESH_TICKS).then_some(r)
                    })
                };
                if let Some(rect) = rect
                    && inside_rect(rect, mx, my)
                    && let Some(menu) = local_menu(host)
                    && let Some(result) = craft_result_slot(host, menu)
                    && matches!(menu.slot(host, result), Some(None))
                {
                    *pending = Some(now);
                    armed = true;
                }
            }
            if !armed {
                *pending = None;
            }
        }
        if !matches!(event.button, 0 | 1) {
            return Flow::Continue;
        }
        if id == "creative" {
            // 只认创造模式“物品/搜索”页的展示格；创造界面里的生存背包、快捷栏不插手。
            if !on_creative_palette(&event.screen) {
                return Flow::Continue;
            }
            let Some(item) = host.screen_hovered_item() else { return Flow::Continue };
            // 只能叠一个的东西（工具、护甲、武器、盾牌）一律不插手，走原版。
            if host.max_stack_size(item).unwrap_or(64) <= 1 {
                return Flow::Continue;
            }
            *lock() = Some(Hold {
                slot: None,
                creative: Some(item),
                start: now,
                hold_ticks: HOLD_STACKABLE,
                given: 0,
                acc: 0,
            });
            return Flow::Continue;
        }
        if id != "inventory" {
            return Flow::Continue;
        }
        let Some(menu) = local_menu(host) else { return Flow::Continue };
        let Some(boxes) = menu.slot_boxes(host) else { return Flow::Continue };
        let [mx, my] = event.screen.mouse;
        let Some(slot) = hit(&boxes, mx, my) else { return Flow::Continue };
        // 空格子或单件物品没有“整叠”可取，直接走原版点击。
        let Some(Some(stack)) = menu.slot(host, slot) else { return Flow::Continue };
        if menu.slot_kinds(host).and_then(|k|craft_target(&k))==Some(slot){
            *craft_lock()=None;
            if event.button==0{*craft_hold_lock()=arm_craft(host,menu,slot,&stack,now);}
            // Short click remains native; only an actual sustained press
            // reaches the bounded recipe state machine.
            return Flow::Continue;
        }
        if host.max_stack_size(stack.item()).unwrap_or(64) <= 1 {
            return Flow::Continue;
        }
        *lock() = Some(Hold {
            slot: Some(slot),
            creative: None,
            start: now,
            hold_ticks: HOLD_STACKABLE,
            given: 0,
            acc: 0,
        });
        Flow::Continue
    }

    fn screen_mouse_button_released_pre(
        &self,
        _host: &dyn ClientHost,
        _event: &mut ScreenMouseButtonReleasedPreEvent<'_>,
    ) -> Flow {
        // 抬手就结束这次按住；短按完全交给原版。
        *lock() = None;
        *craft_hold_lock()=None;
        Flow::Continue
    }

    fn client_level_unload(&self,_:&mut dyn ClientHost,_:&mut ClientLevelUnloadEvent<'_>){*craft_hold_lock()=None;}

    fn recipe_book_render(
        &self,
        _host: &dyn ClientHost,
        event: &mut RecipeBookRenderEvent<'_>,
    ) {
        let now = TICKS.load(Ordering::Relaxed);
        *book_lock() = Some((event.rect, now));
    }

    fn client_tick_post(&self, host: &mut dyn ClientHost, _event: &mut ClientTickPostEvent) {
        let now = TICKS.fetch_add(1, Ordering::Relaxed) + 1;
        tick_quick_craft(host, now);
        tick_craft_hold(host,now);
        let mut guard = lock();
        let Some(hold) = guard.as_mut() else { return };
        if now.wrapping_sub(hold.start) < hold.hold_ticks {
            return;
        }
        // 容器界面：整叠一次到手，做完就等抬手。
        if let Some(slot) = hold.slot {
            *guard = None;
            drop(guard);
            bulk_take(host, slot);
            return;
        }
        let Some(item) = hold.creative else {
            *guard = None;
            return;
        };
        if !screen_is(host, "creative") {
            *guard = None;
            return;
        }
        // 节奏：攒够五分之几个才给，一开始先给一个免得看着没反应。
        hold.acc += RATE_STEP;
        let mut step = hold.acc / RATE_DIV;
        hold.acc %= RATE_DIV;
        if step == 0 && hold.given == 0 {
            step = 1;
        }
        if step == 0 {
            return;
        }
        hold.given = hold.given.saturating_add(step);
        drop(guard);
        let _ = host.give(item, step);
        pickup_sound(host);
    }
}

#[cfg(test)]
mod tests{
 use super::*;
 #[test]fn only_real_unique_two_or_three_square_result(){
  for grid in [4,9]{let mut k=vec![MenuSlotKind::Result];k.extend((0..grid).map(|_|MenuSlotKind::CraftingGrid));k.extend((0..36).map(MenuSlotKind::Player));assert_eq!(craft_target(&k),Some(0));}
  assert_eq!(craft_target(&[MenuSlotKind::Input,MenuSlotKind::Result]),None);
  let mut k=vec![MenuSlotKind::Result,MenuSlotKind::Result];k.extend((0..4).map(|_|MenuSlotKind::CraftingGrid));assert_eq!(craft_target(&k),None);
 }
 #[test]fn only_whole_recipe_fits_cursor(){
  assert!(can_take_recipe(60,4,64));assert!(!can_take_recipe(61,4,64));assert!(!can_take_recipe(64,1,64));
  assert!(can_take_recipe(0,1,1));assert!(!can_take_recipe(1,1,1));assert!(!can_take_recipe(0,0,64));
 }
 #[test]fn stow_whole_stack_only_merge_then_empty_never_equipment(){
  let slots=[(1,36,Some(0)),(5,0,Some(63)),(6,1,Some(0)),(7,2,Some(20)),(8,3,None)];
  assert_eq!(storage_destination(&slots,40,64),Some((7,20)));
  assert_eq!(storage_destination(&slots,64,64),Some((6,0)));
  assert_eq!(storage_destination(&[(1,40,Some(0)),(2,0,Some(63)),(3,1,None)],64,64),None);
  assert_eq!(storage_destination(&[(2,0,Some(60))],5,64),None);
 }
 #[test]fn no_resend_without_observed_cursor_or_destination_change(){
  let take=AwaitCraft::Take{before:4,after:8,sent:100};
  assert_eq!(craft_ack(take,4,None,101),Ack::Wait);assert_eq!(craft_ack(take,8,None,101),Ack::Complete);
  assert_eq!(craft_ack(take,4,None,112),Ack::Stop);assert_eq!(craft_ack(take,12,None,103),Ack::Stop);
  let stow=AwaitCraft::Store{slot:5,before:20,after:64,carried:44,sent:200};
  assert_eq!(craft_ack(stow,44,Some(20),201),Ack::Wait);assert_eq!(craft_ack(stow,0,Some(64),201),Ack::Complete);
  assert_eq!(craft_ack(stow,0,Some(20),201),Ack::Stop);assert_eq!(craft_ack(stow,44,Some(64),201),Ack::Stop);
 }
 #[test]fn bounded_repeated_batches_conserve_recipe_outputs(){
  let mut ingredients=40;let mut cursor=0;let mut delivered=0;
  while ingredients>0{
   if can_take_recipe(cursor,4,64){ingredients-=1;cursor+=4;}
   else{assert_eq!(storage_destination(&[(9,0,Some(0))],cursor,64),Some((9,0)));delivered+=cursor;cursor=0;}
   assert_eq!(ingredients*4+cursor+delivered,160);
  }
  assert_eq!(delivered+cursor,160);assert!(cursor<=64);
 }
}
