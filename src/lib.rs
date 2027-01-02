//! Bulk Take: native click gestures, ordinary and creative stack pickup.
//! Recipe-book clicks only place ingredients; long press on the actual
//! crafting result performs native bulk crafting and safe exact refills.
//! Client only; the server remains authoritative for all items.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use mod_api::*;

/// 可堆叠物品：按住多少 tick 才算长按、开始补量（20 tick = 1 秒，8 tick ≈ 0.4 秒）。
const HOLD_STACKABLE: u64 = 8;
/// 补量速度：每 tick 加 8 个“五分之一个”，平均每 tick 1.6 个 —— 40 tick（2 秒）凑满 64。
const RATE_STEP: u32 = 8;
const RATE_DIV: u32 = 5;

// Native QuickMove consumes the whole prepared grid via the engine's recipe
// loop. To continue beyond the initial one-set book placement, refill only
// the EXACT original ingredient pattern using normal pickup/drag clicks.
// No recipe guessing, raw packet, Shift-key simulation, give or item writes.
const CRAFT_INTERVAL:u64=2;
const CRAFT_ACK_TIMEOUT:u64=40;
const CRAFT_BATCH_CAP:u32=64;
const CRAFT_MAX_ACTIONS:u16=128;

#[derive(Clone,Copy,Debug,Eq,PartialEq)]
enum Ack{Complete,Wait,Stop}
fn transition_counts(before:&[u32],after:&[u32],now:&[u32],elapsed:u64)->Ack{
 if before.len()!=after.len()||after.len()!=now.len(){return Ack::Stop}
 if now==after{return Ack::Complete}
 if elapsed>=CRAFT_ACK_TIMEOUT||now.iter().zip(before.iter().zip(after)).any(|(n,(b,a))|*n<(*b).min(*a)||*n>(*b).max(*a)){Ack::Stop}else{Ack::Wait}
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
#[derive(Clone)]
struct GridCell{slot:usize,template:Option<ItemStack>,cap:u32}
struct Refill{
 source:usize,resource:ItemResource,source_before:u32,source_after:u32,
 targets:Vec<usize>,precise:bool,grid_before:Vec<u32>,grid_after:Vec<u32>,
}
enum Pending{
 Store{slot:usize,before:u32,after:u32,carried:u32,sent:u64},
 Fill{plan:Refill,sent:u64},
 Quick{grid:Vec<u32>,output_total:u32,sent:u64},
}
struct CraftHold{
 menu:MenuRef,result:usize,resource:ItemResource,output:u32,grid:Vec<GridCell>,
 start:u64,next:u64,pending:Option<Pending>,actions:u16,empty_since:Option<u64>,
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
fn grid_counts(host:&dyn ClientHost,menu:MenuRef,grid:&[GridCell])->Option<Vec<u32>>{
 grid.iter().map(|cell|match (&cell.template,menu.slot(host,cell.slot)?){
  (_,None)=>Some(0),
  (Some(t),Some(s)) if ItemResource::of(t).matches(&s)&&s.count()<=cell.cap=>Some(s.count()),
  _=>None,
 }).collect()
}
type PlayerSlots=Vec<(usize,u32,Option<ItemStack>)>;
fn player_slots(host:&dyn ClientHost,menu:MenuRef,kinds:&[MenuSlotKind])->Option<PlayerSlots>{
 let mut seen=[false;36]; let mut out=Vec::with_capacity(36);
 for (slot,kind) in kinds.iter().enumerate(){
  let MenuSlotKind::Player(index)=kind else{continue};
  if *index>=36{continue}
  if seen[*index as usize]{return None}
  seen[*index as usize]=true;
  out.push((slot,*index,menu.slot(host,slot)?));
 }
 (out.len()==36).then_some(out)
}
fn output_total(slots:&PlayerSlots,resource:&ItemResource)->u32{
 slots.iter().filter_map(|(_,_,s)|matching_count(s.clone(),resource)).fold(0,u32::saturating_add)
}
// Native split drag adds floor(source/target_count) to each target, capped
// at its actual stack maximum. Only choose distinct below-target cells,
// and explicitly return the residue to the same source slot.
fn split_refill(counts:&[u32],group:&[usize],source:u32,cap:u32,target:u32)->Option<(Vec<usize>,Vec<u32>,u32,bool)>{
 if source==0||cap==0||target==0{return None}
 let mut targets:Vec<_>=group.iter().copied().filter(|&i|counts.get(i).is_some_and(|&n|n<target.min(cap))).collect();
 targets.sort_by_key(|&i|(counts[i],i));targets.dedup();targets.truncate(source as usize);
 if targets.is_empty(){return None}
 let share=source/(targets.len() as u32);
 let mut after=counts.to_vec();let mut used=0u32;
 // Native split is fast when it fits the attainable batch. When an abundant
 // ingredient would exceed the scarce ingredient's limit, place only the
 // needed units (at most 16 native right clicks in a single batch).
 let precise=targets.iter().any(|&i|counts[i].saturating_add(share).min(cap)>target);
 if precise{
  let mut exact=Vec::new();
  while used<source.min(16){
   let Some(i)=targets.iter().copied().filter(|&i|after[i]<target.min(cap)).min_by_key(|&i|(after[i],i))else{break};
   after[i]+=1;used+=1;exact.push(i);
  }
  targets=exact;
 }else{
  for &i in &targets{
   let n=share.min(cap.saturating_sub(after[i]));after[i]+=n;used=used.checked_add(n)?;
  }
 }
 if used==0{return None}
 Some((targets,after,source.checked_sub(used)?,precise))
}
fn ingredient_groups(grid:&[GridCell])->Vec<Vec<usize>>{
 let mut groups:Vec<Vec<usize>>=Vec::new();
 for (i,c) in grid.iter().enumerate(){
  let Some(s)=c.template.as_ref()else{continue};
  if let Some(g)=groups.iter_mut().find(|g|grid[g[0]].template.as_ref().is_some_and(|t|ItemResource::of(t).matches(s))){g.push(i)}else{groups.push(vec![i])}
 }
 groups
}
fn make_refill(grid:&[GridCell],current:&[u32],players:&PlayerSlots)->Option<Refill>{
 let groups=ingredient_groups(grid);if groups.is_empty(){return None}
 let mut target=CRAFT_BATCH_CAP;
 for g in &groups{
  let r=ItemResource::of(grid[g[0]].template.as_ref()?);
  let available:u32=players.iter().filter_map(|(_,_,s)|matching_count(s.clone(),&r)).fold(0,u32::saturating_add);
  let in_grid:u32=g.iter().map(|&i|current[i]).sum();
  let cap=g.iter().map(|&i|grid[i].cap).min()?;
  target=target.min(cap).min(available.saturating_add(in_grid)/(g.len() as u32));
 }
 if target==0{return None}
 for g in groups{
  let r=ItemResource::of(grid[g[0]].template.as_ref()?);
  let cap=g.iter().map(|&i|grid[i].cap).min()?;
  let Some((source,n))=players.iter().filter_map(|(i,_,s)|matching_count(s.clone(),&r).filter(|&n|n>0&&n<=cap).map(|n|(*i,n))).max_by_key(|&(_,n)|n)else{continue};
  let Some((targets,after,left,precise))=split_refill(current,&g,n,cap,target)else{continue};
  return Some(Refill{source,resource:r,source_before:n,source_after:left,targets:targets.into_iter().map(|i|grid[i].slot).collect(),precise,grid_before:current.to_vec(),grid_after:after})
 }
 None
}
fn arm_craft(host:&dyn ClientHost,menu:MenuRef,result:usize,stack:&ItemStack,now:u64)->Option<CraftHold>{
 let resource=ItemResource::of(stack);
 // A pre-existing incompatible cursor must never be moved by the gesture.
 matching_count(menu.carried(host)?,&resource)?;
 let kind=menu.kind(host)?;
 if kind.as_deref().is_some_and(|k|k!="minecraft:crafting"){return None}
 let kinds=menu.slot_kinds(host)?;
 if craft_target(&kinds)!=Some(result){return None}
 let mut grid=Vec::new();
 for (slot,k) in kinds.iter().enumerate(){
  if *k!=MenuSlotKind::CraftingGrid{continue}
  let template=menu.slot(host,slot)?;
  let cap=match template.as_ref(){Some(s)=>stack_capacity(host,s)?.min(menu.slot_holds(host,slot,s)?).min(CRAFT_BATCH_CAP),None=>0};
  grid.push(GridCell{slot,template,cap});
 }
 if grid.iter().all(|c|c.template.is_none()){return None}
 Some(CraftHold{menu,result,resource,output:stack.count(),grid,start:now,next:now,pending:None,actions:0,empty_since:None})
}
fn poll_craft_hold(host:&mut dyn ClientHost,now:u64,hold:&mut CraftHold)->bool{
 if !screen_is(host,"inventory")||local_menu(host)!=Some(hold.menu){return false}
 let menu=hold.menu;
 let Some(kinds)=menu.slot_kinds(host)else{return false};
 if craft_target(&kinds)!=Some(hold.result)||hold.grid.iter().any(|c|kinds.get(c.slot)!=Some(&MenuSlotKind::CraftingGrid)){return false}
 let Some(rect)=menu.slot_boxes(host).and_then(|b|b.get(hold.result).copied().flatten())else{return false};
 let [x,y]=host.cursor();if !inside_rect(rect,x,y){return false}
 if now.saturating_sub(hold.start)<HOLD_STACKABLE{return true}
 let Some(carried)=menu.carried(host)else{return false};
 let Some(current)=grid_counts(host,menu,&hold.grid)else{return false};
 let Some(players)=player_slots(host,menu,&kinds)else{return false};
 if let Some(p)=hold.pending.as_ref(){
  let ack=match p{
   Pending::Store{slot,before,after,carried:old,sent}=>{
    let Some(c)=matching_count(carried.clone(),&hold.resource)else{return false};
    let Some(d)=menu.slot(host,*slot).and_then(|s|matching_count(s,&hold.resource))else{return false};
    transition_counts(&[*old,*before],&[0,*after],&[c,d],now.saturating_sub(*sent))
   }
   Pending::Fill{plan,sent}=>{
    let Some(c)=matching_count(carried.clone(),&plan.resource)else{return false};
    let Some(src)=menu.slot(host,plan.source).and_then(|s|matching_count(s,&plan.resource))else{return false};
    let elapsed=now.saturating_sub(*sent);
    if c==0&&src==plan.source_after&&current==plan.grid_after{Ack::Complete}
    else if elapsed>=CRAFT_ACK_TIMEOUT||c>plan.source_before||src>plan.source_before||transition_counts(&plan.grid_before,&plan.grid_after,&current,elapsed)==Ack::Stop{Ack::Stop}
    else{Ack::Wait}
   }
   Pending::Quick{grid,output_total:before,sent}=>{
    if carried.is_some(){return false}
    let after=output_total(&players,&hold.resource);
    if current!=*grid&&after>=before.saturating_add(hold.output){Ack::Complete}
    else if now.saturating_sub(*sent)>=CRAFT_ACK_TIMEOUT{Ack::Stop}
    else{Ack::Wait}
   }
  };
  match ack{Ack::Wait=>return true,Ack::Stop=>return false,Ack::Complete=>{hold.pending=None;hold.empty_since=None;}}
 }
 if now<hold.next{return true}
 if hold.actions>=CRAFT_MAX_ACTIONS{return false}
 // The initial native short press may have already taken one result.
 // Stow that output before using the empty-cursor QuickMove/refill path.
 if let Some(stack)=carried.as_ref(){
  if !hold.resource.matches(stack){return false}
  let Some(cap)=stack_capacity(host,stack)else{return false};
  let slots:Vec<_>=players.iter().map(|(slot,index,s)|(*slot,*index,matching_count(s.clone(),&hold.resource))).collect();
  let Some((slot,before))=storage_destination(&slots,stack.count(),cap)else{return false};
  if !menu.click(host,&[MenuClick::Pickup{slot:Some(slot),button:MouseButton::Left}]){return false}
  hold.pending=Some(Pending::Store{slot,before,after:before+stack.count(),carried:stack.count(),sent:now});
 }else{
  let Some(result)=menu.slot(host,hold.result)else{return false};
  let wrong_result=result.as_ref().is_some_and(|s|!hold.resource.matches(s)||s.count()!=hold.output);
  if wrong_result&&!hold.grid.iter().zip(&current).any(|(c,n)|c.template.is_some()&&*n==0){return false}
  // Fill the observed pattern up to the maximum supported by the exact items
  // actually available. No guesses by output ID, no other ingredients touched.
  if let Some(plan)=make_refill(&hold.grid,&current,&players){
   if menu.slot_gives(host,plan.source)!=Some(true){return false}
   let Some(Some(source))=menu.slot(host,plan.source)else{return false};
   if !plan.resource.matches(&source)||source.count()!=plan.source_before{return false}
   for &slot in &plan.targets{
    let Some(i)=hold.grid.iter().position(|c|c.slot==slot)else{return false};
    if !menu.slot_holds(host,slot,&source).is_some_and(|cap|cap>=plan.grid_after[i]){return false}
   }
   let mut clicks=vec![MenuClick::Pickup{slot:Some(plan.source),button:MouseButton::Left}];
   if plan.precise{for &slot in &plan.targets{clicks.push(MenuClick::Pickup{slot:Some(slot),button:MouseButton::Right});}}
   else if plan.targets.len()==1{clicks.push(MenuClick::Pickup{slot:Some(plan.targets[0]),button:MouseButton::Left});}
   else{clicks.push(MenuClick::Drag{kind:DragKind::Split,slots:plan.targets.clone()});}
   if plan.source_after>0{clicks.push(MenuClick::Pickup{slot:Some(plan.source),button:MouseButton::Left});}
   if !menu.click(host,&clicks){return false}
   hold.pending=Some(Pending::Fill{plan,sent:now});
  }else if result.is_some()&&!wrong_result{
   let before=output_total(&players,&hold.resource);
   if !menu.click(host,&[MenuClick::QuickMove{slot:hold.result}]){return false}
   hold.pending=Some(Pending::Quick{grid:current,output_total:before,sent:now});
   pickup_sound(host);
  }else{
   // Server may be updating output just after a successful fill.
   if hold.grid.iter().zip(&current).any(|(c,n)|c.template.is_some()&&*n==0){return false}
   let start=*hold.empty_since.get_or_insert(now);
   return now.saturating_sub(start)<CRAFT_ACK_TIMEOUT;
  }
 }
 hold.actions+=1;hold.next=now.saturating_add(CRAFT_INTERVAL);true
}
fn tick_craft_hold(host:&mut dyn ClientHost,now:u64){
 let Some(mut hold)=craft_hold_lock().take()else{return};
 if poll_craft_hold(host,now,&mut hold){*craft_hold_lock()=Some(hold);}
}

/// One held ordinary or creative pickup.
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

static HOLD: Mutex<Option<Hold>> = Mutex::new(None);
static BOOK_PANEL:Mutex<Option<([f32;4],bool,u64)>>=Mutex::new(None);
static TICKS: AtomicU64 = AtomicU64::new(0);
static SOUND_TICK: AtomicU64 = AtomicU64::new(0);

/// 面板位置多久内算“当前还开着”。
fn lock() -> std::sync::MutexGuard<'static, Option<Hold>> {
    HOLD.lock().unwrap_or_else(|e| e.into_inner())
}

fn inside_rect(rect: [f32; 4], x: f32, y: f32) -> bool {
    x >= rect[0] && x < rect[0] + rect[2] && y >= rect[1] && y < rect[1] + rect[3]
}

/// 当前打开的是带合成格的菜单时，返回结果槽位下标（背包 2×2 或工作台 3×3）。
/// 熔炉等只有输出槽、没有合成格的菜单不算。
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
        // Recipe-book input stays native; a panel covering the menu must
        // never be treated as a result-slot press, even while held.
        let [mx,my]=event.screen.mouse;
        if id=="inventory"&&BOOK_PANEL.lock().unwrap_or_else(|e|e.into_inner()).as_ref().is_some_and(|(r,cover,seen)|now.saturating_sub(*seen)<=2&&(*cover||inside_rect(*r,mx,my))){return Flow::Continue}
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

    fn client_level_unload(&self,_:&mut dyn ClientHost,_:&mut ClientLevelUnloadEvent<'_>){
        *craft_hold_lock()=None;*BOOK_PANEL.lock().unwrap_or_else(|e|e.into_inner())=None;
    }
    fn recipe_book_render(&self,_:&dyn ClientHost,event:&mut RecipeBookRenderEvent<'_>){
        *BOOK_PANEL.lock().unwrap_or_else(|e|e.into_inner())=Some((event.rect,event.covers_menu,TICKS.load(Ordering::Relaxed)));
    }

    fn client_tick_post(&self, host: &mut dyn ClientHost, _event: &mut ClientTickPostEvent) {
        let now = TICKS.fetch_add(1, Ordering::Relaxed) + 1;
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
 #[test]fn stow_whole_stack_only_merge_then_empty_never_equipment(){
  let slots=[(1,36,Some(0)),(5,0,Some(63)),(6,1,Some(0)),(7,2,Some(20)),(8,3,None)];
  assert_eq!(storage_destination(&slots,40,64),Some((7,20)));
  assert_eq!(storage_destination(&slots,64,64),Some((6,0)));
  assert_eq!(storage_destination(&[(1,40,Some(0)),(2,0,Some(63)),(3,1,None)],64,64),None);
 }
 #[test]fn staggered_native_inventory_updates_wait_for_complete(){
  assert_eq!(transition_counts(&[4,20],&[0,24],&[0,20],2),Ack::Wait);
  assert_eq!(transition_counts(&[4,20],&[0,24],&[4,24],2),Ack::Wait);
  assert_eq!(transition_counts(&[4,20],&[0,24],&[0,24],2),Ack::Complete);
  assert_eq!(transition_counts(&[4,20],&[0,24],&[0,20],40),Ack::Stop);
  assert_eq!(transition_counts(&[4,20],&[0,24],&[0,25],2),Ack::Stop);
 }
 #[test]fn split_refill_conserves_and_leaves_remainder(){
  let (t,a,left,precise)=split_refill(&[0,0,0,0],&[0,1,2],64,64,21).unwrap();
  assert!(!precise);assert_eq!(t,vec![0,1,2]);assert_eq!(a,vec![21,21,21,0]);assert_eq!(left,1);
  let(t,a,left,precise)=split_refill(&[63,0,0,4],&[0,1,2],2,64,64).unwrap();
  assert!(!precise);assert_eq!(t,vec![1,2]);assert_eq!(a,vec![63,1,1,4]);assert_eq!(left,0);
  assert!(split_refill(&[64,64],&[0,1],64,64,64).is_none());
 }
 #[test]fn abundant_ingredient_only_fills_the_attainable_recipe_count(){
  let(t,a,left,precise)=split_refill(&[0,0],&[0],64,64,1).unwrap();
  assert!(precise);assert_eq!(t,vec![0]);assert_eq!(a,vec![1,0]);assert_eq!(left,63);
  let(t,a,left,precise)=split_refill(&[0,0,0],&[0,1,2],64,64,2).unwrap();
  assert!(precise);assert_eq!(a,vec![2,2,2]);assert_eq!(left,58);assert_eq!(t.len(),6);
 }
 #[test]fn native_bulk_batches_can_refill_past_first_recipe_and_full_stack(){
  // Two identical ingredients produce four results; initial one recipe used
  // by vanilla click leaves empty grid. Refill repeatedly from inventory .
  let mut stock=100u32;let mut result=4u32;let mut grid=vec![0,0];
  while stock>=2{
   let n=stock.min(64); let (_,a,left,_)=split_refill(&grid,&[0,1],n,64,(stock/2).min(64)).unwrap();
   let recipes=a[0].min(a[1]);assert!(recipes>0);
   stock-=n-left;result+=4*recipes;grid=vec![a[0]-recipes,a[1]-recipes];
  }
  assert_eq!(result,204);assert_eq!(stock,0);assert_eq!(grid,vec![0,0]);
 }
}
