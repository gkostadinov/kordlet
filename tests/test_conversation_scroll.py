"""Execute shared feed behavior against deterministic browser geometry/events."""
from pathlib import Path
import json
import shutil
import subprocess
import unittest


BROWSER = r'''
const fs = require('node:fs'), vm = require('node:vm'), assert = require('node:assert/strict');
class Events {
  constructor() { this.listeners = new Map(); }
  addEventListener(name, callback) { if (!this.listeners.has(name)) this.listeners.set(name, new Set()); this.listeners.get(name).add(callback); }
  removeEventListener(name, callback) { this.listeners.get(name)?.delete(callback); }
  emit(name, value={}) { for (const callback of [...(this.listeners.get(name)||[])]) callback({target:this,...value}); }
  count() { return [...this.listeners.values()].reduce((n,set)=>n+set.size,0); }
}
class Feed extends Events {
  constructor(height=1000, viewport=200) { super(); this.scrollHeight=height; this.clientHeight=viewport; this.top=0; this.children=new Set(); }
  get scrollTop() { return this.top; }
  set scrollTop(value) { this.top=Math.max(0,Math.min(this.scrollHeight-this.clientHeight,value)); }
  contains(value) { return this.children.has(value); }
  userTop(value) { this.scrollTop=value; this.emit('scroll'); }
}
const window = new Events(); window.document={activeElement:null}; window.visualViewport=new Events();
let sequence=0; const frames=new Map(), observers=[];
window.requestAnimationFrame = fn=>{ const id=++sequence; frames.set(id,fn); return id; };
window.cancelAnimationFrame = id=>frames.delete(id);
window.ResizeObserver = class {
 constructor(fn) { this.fn=fn; this.targets=[]; this.disconnected=false; observers.push(this); }
 observe(value) { this.targets.push(value); }
 disconnect() { this.disconnected=true; }
};
window.matchMedia=()=>({matches:true});
function flush() { for(let step=0;frames.size&&step<10;step++) { const pending=[...frames.values()]; frames.clear(); for(const fn of pending)fn(); } assert.equal(frames.size,0); }
function resized() { for(const observer of observers)if(!observer.disconnected)observer.fn(); flush(); }
vm.runInNewContext(fs.readFileSync(SOURCE,'utf8'), {window});
const shared=window.KordletConversation;
function make(key='run:one', feed=new Feed(), content=new Feed()) {
 const states=[]; const controller=shared.create({scroller:feed,content,key,onState:s=>states.push({...s})});
 flush(); return {controller,feed,content,states};
}
'''


@unittest.skipUnless(shutil.which('node'), 'Node.js is required for browser helper tests')
class ConversationScrollTests(unittest.TestCase):
    def run_js(self, case):
        source = Path(__file__).parents[1] / 'swarmhub/static/conversation.js'
        script = 'const SOURCE=' + json.dumps(str(source)) + ';\n' + BROWSER + '\n' + case
        result = subprocess.run([shutil.which('node'), '-e', script], capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_first_open_send_and_following_incoming_reply(self):
        self.run_js(r'''
const {controller:c,feed:f}=make();
assert.equal(f.scrollTop,800); assert.equal(c.state().following,true);
c.beforeUpdate(); f.scrollHeight=1300; c.afterUpdate({kind:'message'}); flush();
assert.equal(f.scrollTop,1100); assert.equal(c.state().unread,0);
f.emit('wheel',{deltaY:-25}); f.userTop(600);
c.beforeUpdate(); f.scrollHeight=1500; c.afterUpdate({kind:'message'}); flush();
assert.equal(f.scrollTop,600); assert.equal(c.state().following,false); assert.equal(c.state().unread,1);
c.followLatest(); assert.equal(f.scrollTop,1300); assert.equal(c.state().unread,0);
c.beforeUpdate(); f.scrollHeight=1600; c.afterUpdate({kind:'activity'}); flush();
assert.equal(f.scrollTop,1400); assert.equal(c.state().following,true);
''')

    def test_reading_history_survives_poll_activity_and_async_resize(self):
        self.run_js(r'''
const {controller:c,feed:f}=make(); f.userTop(350);
c.beforeUpdate(); f.scrollHeight=1200; c.afterUpdate({kind:'message'}); flush();
assert.equal(f.scrollTop,350); assert.equal(c.state().unread,1);
c.beforeUpdate(); c.afterUpdate(); flush(); assert.equal(c.state().unread,1);
c.beforeUpdate(); c.afterUpdate({kind:'activity'}); flush(); assert.equal(c.state().unread,2);
f.scrollHeight=1800; resized(); window.emit('resize'); flush();
assert.equal(f.scrollTop,350); assert.equal(c.state().following,false); assert.equal(c.state().unread,2);
c.followLatest(); assert.equal(f.scrollTop,1600); assert.equal(c.state().unread,0);
''')

    def test_up_near_bottom_pauses_and_real_down_to_bottom_resumes(self):
        self.run_js(r'''
const {controller:c,feed:f}=make(); f.userTop(790);
assert.equal(c.state().following,false,'upward movement pauses even inside bottom threshold');
c.beforeUpdate(); f.scrollHeight=1200; c.afterUpdate({kind:'message'}); flush();
assert.equal(f.scrollTop,790); assert.equal(c.state().unread,1);
f.userTop(990); assert.equal(c.state().following,true); assert.equal(c.state().unread,0);
f.scrollHeight=1300; resized(); assert.equal(f.scrollTop,1100);
''')

    def test_programmatic_scroll_events_never_masquerade_as_user_up(self):
        self.run_js(r'''
const {controller:c,feed:f}=make(); f.emit('scroll');
assert.equal(c.state().following,true);
c.beforeUpdate(); f.scrollHeight=700; c.afterUpdate(); f.emit('scroll'); flush();
assert.equal(f.scrollTop,500); assert.equal(c.state().following,true);
f.emit('wheel',{deltaY:-15}); f.userTop(480);
c.beforeUpdate(); f.scrollHeight=900; c.afterUpdate({kind:'activity'}); f.emit('scroll'); flush();
assert.equal(f.scrollTop,480); assert.equal(c.state().following,false);
''')

    def test_conversation_navigation_recreation_and_auth_reset(self):
        self.run_js(r'''
const {controller:c,feed:f,content}=make('run:a'); f.userTop(310);
c.afterUpdate({kind:'message'}); c.setKey('brainstorm:b'); flush(); assert.equal(f.scrollTop,800);
f.userTop(200); c.setKey('run:a'); flush();
assert.equal(f.scrollTop,310); assert.equal(c.state().following,false); assert.equal(c.state().unread,1);
c.destroy(); const next=make('run:a',f,content); assert.equal(f.scrollTop,310);
shared.reset(); assert.equal(f.count(),0); assert.equal(content.count(),0); assert.equal(window.count(),0);
const fresh=make('run:a',f,content); assert.equal(f.scrollTop,800); assert.equal(fresh.controller.state().unread,0);
''')

    def test_keyboard_and_touch_up_pause_without_hijacking_input(self):
        self.run_js(r'''
const {controller:c,feed:f,content}=make();
f.emit('keydown',{key:'PageUp',target:{tagName:'DIV'}}); assert.equal(c.state().following,false);
c.followLatest(); f.emit('touchstart',{touches:[{clientY:100}]}); f.emit('touchmove',{touches:[{clientY:140}]});
assert.equal(c.state().following,false);
c.followLatest(); f.emit('keydown',{key:'ArrowUp',target:{tagName:'TEXTAREA'}}); assert.equal(c.state().following,true);
const input={tagName:'TEXTAREA'}; content.children.add(input); window.document.activeElement=input;
content.emit('focusin',{target:input}); f.userTop(420);
c.afterUpdate({kind:'message'}); f.scrollHeight=1500; resized();
assert.equal(f.scrollTop,420); assert.equal(c.state().following,false);
window.document.activeElement=null; c.followLatest(); assert.equal(f.scrollTop,1300);
''')

    def test_viewport_keyboard_and_growth_follow_without_focus_or_smooth_scroll(self):
        self.run_js(r'''
const {controller:c,feed:f}=make();
f.scrollTo=()=>{throw new Error('No smooth/animated scroll implementation permitted');};
f.focus=()=>{throw new Error('The feed must never steal input focus');};
f.clientHeight=100; window.visualViewport.emit('resize'); flush(); assert.equal(f.scrollTop,900);
f.scrollHeight=1400; resized(); assert.equal(f.scrollTop,1300);
f.userTop(300); f.clientHeight=200; window.visualViewport.emit('resize'); flush(); assert.equal(f.scrollTop,300);
''')

    def test_destroy_removes_observers_events_and_pending_frames(self):
        self.run_js(r'''
const {controller:c,feed:f,content}=make();
window.emit('resize'); assert.ok(frames.size>0); c.destroy();
assert.equal(frames.size,0); assert.equal(f.count(),0); assert.equal(content.count(),0);
assert.equal(window.count(),0); assert.equal(window.visualViewport.count(),0); assert.ok(observers.every(o=>o.disconnected));
const top=f.scrollTop; f.scrollHeight=2000; resized(); f.emit('wheel',{deltaY:-1}); c.afterUpdate({forceFollow:true});
assert.equal(f.scrollTop,top);
''')

    def test_explicit_plan_question_jump_stays_reading_until_real_user_or_latest(self):
        self.run_js(r'''
const {controller:c,feed:f}=make();
c.pauseFollowing(); f.userTop(795); assert.equal(c.state().following,false);
f.scrollHeight=1400; resized(); assert.equal(f.scrollTop,795);
c.afterUpdate({kind:'activity'}); assert.equal(c.state().unread,1);
f.emit('wheel',{deltaY:20}); f.userTop(1195);
assert.equal(c.state().following,true); assert.equal(c.state().unread,0);
''')

    def test_separate_desktop_mobile_feeds_do_not_share_positions_or_unread(self):
        self.run_js(r'''
const run=make('run:one'), draft=make('brainstorm:one',new Feed(2000,500));
run.feed.userTop(250); draft.feed.scrollHeight=2400; resized();
assert.equal(run.feed.scrollTop,250); assert.equal(draft.feed.scrollTop,1900);
run.controller.afterUpdate({kind:'message'}); assert.equal(run.controller.state().unread,1); assert.equal(draft.controller.state().unread,0);
shared.reset(); assert.ok(observers.every(o=>o.disconnected));
''')


if __name__ == '__main__': unittest.main()
