// Run with node wasm-ext/lua/model_frame_test.cjs. Both guests run in real Wasm.
// Fake only the host functions, including the integer notification delivery.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const load = name => fs.readFileSync(path.join(__dirname, name));
const guest = load('rules.wasm');
const marker = Buffer.from('VERA20K_LUA_SOURCE_V1!!\0');
const offset = guest.indexOf(marker) + marker.length;
assert(offset >= marker.length);
const script = Buffer.from(`
function on_start()
    local list = {}
    for i=1,23 do list[i]=i end
    local image = vera.model_frame(list)
    list[1] = 99
    assert(vera.draw_model_frame(42,image,{frames=3,x=200,y=100,to=50,wave=7,period=32,speed=20}) == 0)
end
function on_frame(f)
    if f==16 then
        local mask=vera.model_layers("body",3)
        ticket=assert(vera.transform_layer(42,1,mask,{frames=5,dx=20,to_dx=-20,alpha=80,to_alpha=0}))
        hidden=assert(vera.hide(42,1,4))
    elseif f==17 then
        assert(vera.release_effect(42,hidden)==0)
    elseif f==20 then
        assert(vera.model_afterimage(42,23,3,80))
    elseif f==24 then
        assert(vera.model_rotate(42,1,-37,3,683))
    elseif f==19 then
        assert(vera.release_effect(42,ticket)==0)
    end
end`);
guest.writeUInt32LE(script.length, offset);
guest.fill(0, offset+4, offset+4+65536);
script.copy(guest, offset+4);
const sim = new WebAssembly.Module(guest);
const notify = WebAssembly.Module.customSections(sim, 'vera.notify');
assert.equal(Buffer.from(notify[0]).subarray(7).toString(), 'OreoFrame');
let now=10;
const notes=[];
const env = Object.fromEntries(WebAssembly.Module.imports(sim).map(i=>[i.name,()=>0]));
env.frame=()=>now;
env.send_notify=(h,id,p,n)=>{
    assert.equal(h,42n);
    assert.equal(id,205481457);
    assert(n<=256);
    notes.push(Buffer.from(lua.memory.buffer,p,n).toString('hex'));
    return 0;
};
const lua = new WebAssembly.Instance(sim,{'vera:sim@1.0':env}).exports;
lua.vera_init();
lua.on_scenario_start();
assert.equal(notes.length,2);
const props=['Anchor','AnchorFrame','FrameScaleX','FrameScaleY','FrameWave','FramePeriod','FramePhase','HideAnchor','FrameOffsetX','FrameOffsetY','FrameAlpha','FrameLayers','FrameCapture','FrameAngle'];
const nodes = new Map();
const view=()=>new DataView(ui.memory.buffer);
const ui = new WebAssembly.Instance(new WebAssembly.Module(load('ui.wasm')),{'vera:client@1.0':{
    client_frame:()=>now,
    client_log:(p,n)=>assert.equal(Buffer.from(ui.memory.buffer,p,n).toString(),"OreoFrame full"),
    client_lookup:(k,p,n,out)=>{
        const index=props.indexOf(Buffer.from(ui.memory.buffer,p,n).toString());
        assert(index>=0 && k===19);
        view().setInt32(out,index,true);
        return 0;
    },
    client_node_create:(kind,parent,ptr,len,out)=>{
        assert.equal(kind,8);
        const values={};
        for(let i=ptr;i<ptr+len;i+=16)
            values[props[view().getInt32(i,true)]]=Number(view().getBigInt64(i+8,true));
        const node=BigInt(values.Anchor)+(values.HideAnchor?10000n:0n);
        view().setBigInt64(out,node,true);
        nodes.set(node,values);
        return 0;
    },
    client_set:(id,prop,value)=>{nodes.get(id)[props[prop]]=Number(value);return 0;},
    client_node_remove:id=>{assert(nodes.delete(id));return 0;}
}}).exports;
ui.client_on_start();
function deliver(data) {
    const p=196608;
    const v=view();
    v.setInt32(p,6,true);
    v.setInt32(p+16,205481457,true);
    v.setInt32(p+24,p+32,true);
    v.setInt32(p+28,data.length,true);
    new Uint8Array(ui.memory.buffer,p+32,data.length).set(data);
    ui.client_on_events(p,1);
}
for (const hex of notes) deliver(Buffer.from(hex, 'hex'));
assert.equal(nodes.size,23);
assert.equal(nodes.get(1n).AnchorFrame,1);
assert.equal(nodes.get(1n).FrameWave,7);
for(const x of [200,125,50]){
    ui.client_on_render(0,0);
    assert.equal(nodes.get(1n).FrameScaleX,x);
    assert.equal(nodes.get(23n).FramePhase,(now-10)*20);
    now++;
}
ui.client_on_render(0,0);
assert.equal(nodes.size,0);
console.log('PASS Lua -> 23 current-frame references -> two notifications -> client scale/wave -> cleanup');

// Populate all client slots, then include a new target before a known one.
function batch(ids, scale) {
    const data=Buffer.alloc(80+8*ids.length);
    [now,3,scale,scale,scale,scale,0,32,0,0,...ids].forEach((value,i) =>
        data.writeBigInt64LE(BigInt(value),8*i));
    deliver(data);
}
const ids=Array.from({length:256},(_,i)=>i+1);
for(let i=0;i<ids.length;i+=22) batch(ids.slice(i,i+22),100);
assert.equal(nodes.size,256);
batch([257,256],75);
assert(!nodes.has(257n));
assert.equal(nodes.get(256n).FrameScaleX,75);
now+=3;
ui.client_on_render(0,0);
assert.equal(nodes.size,0);
console.log('PASS full client slots still accept updates for existing targets');

function advance(t) {
    now=t;
    notes.length=0;
    lua.on_frame();
    for(const hex of notes) deliver(Buffer.from(hex,'hex'));
    ui.client_on_render(0,0);
}
advance(16);
assert.equal(nodes.size,2);
assert.equal(nodes.get(10001n).HideAnchor,1);
assert.equal(nodes.get(1n).FrameLayers,(1<<21)|8);
advance(17);
assert.equal(nodes.size,1);
assert.equal(nodes.get(1n).FrameOffsetX,10);
advance(18);
assert.equal(nodes.get(1n).FrameAlpha,40);
advance(19);
assert.equal(nodes.size,0);
advance(20);
assert(nodes.get(23n).FrameCapture>0);
assert.equal(nodes.get(23n).AnchorFrame,1);
advance(21);
assert.equal(nodes.get(23n).FrameAlpha,40);
advance(23);
assert.equal(nodes.size,0);
console.log("PASS simultaneous hide, offset/alpha interpolation, slot mask, selective early release");

advance(24);
assert.equal(nodes.get(1n).FrameAngle,-37);
advance(25);
assert.equal(nodes.get(1n).FrameAngle,323);
advance(26);
assert.equal(nodes.get(1n).FrameAngle,683);
advance(27);
assert.equal(nodes.size,0);
console.log("PASS signed multi-turn rotation and automatic release");
