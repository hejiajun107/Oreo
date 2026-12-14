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
const props=['Anchor','AnchorFrame','FrameScaleX','FrameScaleY','FrameWave','FramePeriod','FramePhase'];
const nodes = new Map();
const view=()=>new DataView(ui.memory.buffer);
const ui = new WebAssembly.Instance(new WebAssembly.Module(load('ui.wasm')),{'vera:client@1.0':{
    client_frame:()=>now,
    client_log:()=>assert.fail(),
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
        const node=BigInt(values.Anchor);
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
