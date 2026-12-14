// node simulation_test.cjs. Restore a snapshot in a new Wasm instance without reinitializing Lua.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const image = fs.readFileSync(__dirname+'/rules.wasm');
const marker = Buffer.from('VERA20K_LUA_SOURCE_V1!!\0');
const pos = image.indexOf(marker)+marker.length;
assert(pos>=marker.length);
const script = Buffer.from(`
local v=vera
local timer,called=0,0
function on_start()
    assert(select(3,v.find{scope="types"})==0)
    assert(select(3,v.find{scope="supers",type="VioletSpecial"})==0)
    assert(select(3,v.find{scope="supers",type=1<<48})==3)
    assert(select(3,v.find{type=42})==3)
    assert(v.supports("find") and not v.supports("Event","Unknown"))
    assert(select(2,v.try_lookup("Unknown","x"))==4)
    assert(v.distance(v.cell(1,2),v.cell(4,6))==1280)
    assert(v.lerp(100,50,1,3)==83 and not v.offset_cell(v.cell(0,0),-1,1))
    assert(select(2,v.on("Birth",function()end))==3)
    timer=assert(v.on("Timer",function(e)
        assert(e.trigger==timer and e.name=="Timer" and e.cell==v.cell(1,2))
        called=called+1
        if called==2 then assert(v.off(timer)==0) end
    end,{interval=3}))
    local region=assert(v.watch_area({cell=v.cell(1,2),radius=256},function(e)
        v.log(e.name..(e.subject or ""))
    end,1,4))
    assert(region<0)
end
function on_frame(f)
    assert(called==(f==1 and 1 or 2))
end`);
assert(script.length<65536);
image.writeUInt32LE(65536,pos);
image.fill(32,pos+4,pos+4+65536);
script.copy(image,pos+4);
const mod = new WebAssembly.Module(image);
const area = Buffer.from(WebAssembly.Module.customSections(mod,'vera.delivery')[0]);
const ptr = area.readUInt32LE(1);
assert.equal(area.readUInt32LE(5),120*64);
let instance,now=0,created=0,removed=0;
const logs=[];
const view=()=>new DataView(instance.memory.buffer);
const env=Object.fromEntries(WebAssembly.Module.imports(mod).map(i=>[i.name,()=>assert.fail(i.name)]));
env.frame=()=>now;
env.log=(p,n)=>logs.push(Buffer.from(instance.memory.buffer,p,n).toString());
env.trigger_create=(p,n,out)=>{
    assert.equal(n,144);
    assert.equal(view().getInt32(p+32,true),1023);
    assert.equal(view().getInt32(p+40,true),3);
    view().setBigInt64(out,120n,true);
    created++;
    return 0;
};
env.trigger_remove=h=>{assert.equal(h,120n);removed++;return 0;};
env.lookup=(kind,p,n,out)=>{
    assert.equal(kind,7);
    view().setInt32(out,12,true);
    return 0;
};
env.find=(p,n,ids,limit,out)=>{
    const scope=view().getInt32(p,true);
    if(scope===3 || scope===8) {
        assert.equal(view().getBigInt64(p+24,true),(1n<<48n)|(scope===3?0xffffffffn:(7n<<32n)|12n));
        return 0;
    }
    assert.equal(view().getInt32(p+4,true),1);
    view().setInt32(out,1,true);
    view().setBigInt64(out+8,now===2?10n:0n,true);
    view().setBigInt64(ids,now===1?41n:42n,true);
    return 0;
};
const make=()=>new WebAssembly.Instance(mod,{'vera:sim@1.0':env}).exports;
instance=make();
instance.vera_init();
instance.on_scenario_start();
for(now=1;now<=4;now++){
    if(now===2){
        const snapshot=Buffer.from(new Uint8Array(instance.memory.buffer));
        instance=make();
        instance.memory.grow((snapshot.length-instance.memory.buffer.byteLength)/65536);
        new Uint8Array(instance.memory.buffer).set(snapshot);
    }
    view().setInt32(ptr+4,1023,true);
    view().setBigInt64(ptr+8,120n,true);
    view().setBigInt64(ptr+64,(2n<<48n)+65538n,true);
    instance.on_events(ptr,1);
    instance.on_frame();
}
assert.deepEqual(logs,['AreaEnter41','AreaIncomplete','AreaEnter42','AreaLeave41','AreaExpired']);
assert.equal(created,1);
assert.equal(removed,1);
console.log("PASS 64 KiB source, snapshot, callbacks, unsubscribe, incomplete area, expiry");
