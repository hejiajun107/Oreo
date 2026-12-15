// Exercise the distributed binary, not a native Rust copy of the decision code.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const binary = readFileSync(new URL("kratos.wasm", import.meta.url));
const mod = new WebAssembly.Module(binary);
assert.deepEqual(WebAssembly.Module.imports(mod), []);
const { memory, on_decide, __heap_base } = new WebAssembly.Instance(mod).exports;
const area = new DataView(WebAssembly.Module.customSections(mod, "vera.delivery")[0]);
const ptr = area.getUint32(1, true);
assert.ok(__heap_base.value <= ptr && ptr + area.getUint32(5, true) <= memory.buffer.byteLength);
const header = new DataView(memory.buffer, ptr, 160);
const words = new Int32Array(memory.buffer, ptr + 160, 49);
const abi = 0x4b414501n;
const tick = 3;
const input = "kind event age frame health strength ammo capacity money damage counter stacks facts roll used ready limit chance period delay mode slot".split(" ");

function run(kind, params = {}, args = []) {
    new Uint8Array(memory.buffer, ptr, 512).fill(0);
    header.setBigInt64(120, abi, true);
    header.setUint32(148, words.byteOffset, true);
    header.setUint32(152, words.byteLength, true);
    header.setUint32(156, words.byteLength, true);
    const config = {kind, event:tick, age:5, health:40, strength:100, ammo:2, capacity:5,
        money:100, damage:50, counter:4, stacks:2, facts:9, roll:2500, limit:-1, chance:10000, ...params};
    words.set(input.map(name => config[name] ?? 0));
    words.set(args, input.length);
    on_decide(ptr, 1);
    assert.equal(header.getBigInt64(136, true), abi);
    assert.equal(header.getInt32(144, true), 1);
    return {op:words[38], out:Array.from(words.slice(39)), used:words[14], ready:words[15]};
}

// Effect id, name, input changes, parameters, expected primitive and values.
assert.equal(run(0,{event:12,roll:0},[0,10,20]).out[0],1);
assert.equal(run(0,{event:12,roll:10},[0,10,20]).out[0],2);
assert.equal(run(0,{event:12,roll:32},[0,10,20]).out[0],2);
assert.equal(run(0,{event:12,roll:32},[0,10,20]).op,0);
assert.equal(run(38,{},[4,-1,4]).out[1],3);
const cases = [
    [1,"Animation",{event:5},[1,1,1],6,[2]],
    [2,"AttackBeacon",{},[4,1],7,[4,1]],
    [3,"AutoWeapon",{},[1,2],8,[1,2]],
    [4,"Broadcast",{},[2,3],9,[2,3]],
    [5,"CrateBuff",{},[13000,8000,12000,7000,10000],10,[13000,8000,12000,7000,10000]],
    [6,"Counter",{},[6,0,7],11,[7]],
    [7,"CountTrigger",{},[4,6,-1],12,[3,1]],
    [8,"Ammo",{},[7],13,[5]],
    [9,"AmmoTrigger",{},[0,2,1],12,[3,2]],
    [10,"DamageSelf",{period:8},[19],14,[19]],
    [11,"ExtraFire",{event:7,slot:1},[],8,[1,1]],
    [12,"FireSuper",{event:7},[-1,1,0,4],15,[1,0,4]],
    [13,"Host",{},[3],16,[3]],
    [14,"Immune",{event:4},[],26,[0]],
    [15,"Info",{mode:2},[],18,[4]],
    [16,"Mark",{},[],19,[]],
    [17,"Revenge",{event:4},[8000,2000,1000],20,[40,10,5]],
    [18,"Stack",{},[2,0],12,[]],
    [19,"Stand",{facts:128},[16,4,0],21,[1,16,4,0]],
    [20,"Vector",{},[2,0,0,3],22,[17]],
    [21,"TurretSpin",{},[8,20],23,[8,1]],
    [22,"BodySpin",{},[-4,0],23,[-4,0]],
    [23,"Vampire",{event:6},[4000],24,[20]],
    [24,"Copy",{},[1,2,0],25,[0,1,2,0]],
    [25,"Trace",{},[1,0,0],25,[1,1,0,0]],
    [26,"DamageControl",{event:4,mode:3},[20,0,20,4,1],26,[20]],
    [27,"AntiBullet",{},[1,1],27,[1,1]],
    [28,"BlackHole",{},[32,2],28,[32,2]],
    [29,"DamageReaction",{event:4,mode:2},[6000],26,[30]],
    [30,"Deselect",{},[1],29,[1]],
    [31,"DestroyAnim",{event:8},[8,1],6,[2]],
    [32,"DestroySelf",{},[1],30,[1]],
    [33,"DisableWeapon",{},[],31,[]],
    [34,"ECM",{},[1,7],32,[1,7]],
    [35,"Freeze",{},[],33,[]],
    [36,"GiftBox",{event:8},[2,1],16,[2,0]],
    [37,"NoMoneyNoTalk",{},[101],31,[101]],
    [38,"OverrideWeapon",{},[4,-1],34,[-1,1]],
    [39,"Paintball",{},[0xff0000,12500],35,[0xff0000,12500]],
    [40,"Pump",{},[1024,6,0],22,[1024,6]],
    [41,"Scatter",{},[42,42],36,[42,42]],
    [42,"Springy",{},[12000,8000,10000,10],37,[11000,9000,10000]],
    [43,"Teleport",{facts:4,mode:1},[0,256],38,[0,256]],
    [44,"Transform",{},[],39,[]],
];
assert.deepEqual(cases.map(c => c[0]), Array.from({length:44}, (_,i) => i+1));
for (const [id, name, cfg, args, op, out] of cases) {
    const result = run(id,cfg,args);
    assert.equal(result.op,op,name);
    assert.deepEqual(result.out.slice(0,out.length),out,name);
    // Decisions are independent even after unrelated calls with different inputs.
    run(0,{event:2,age:1000},[100,10000]);
    assert.deepEqual(run(id,cfg,args),result,name);
}
assert.equal(run(0,{event:1},[0,1,1]).op,2);
assert.equal(run(0,{event:1},[1,2,0]).op,0);
assert.equal(run(0,{event:1,stacks:0},[1,4,0,1]).op,3);
assert.equal(run(0,{event:2,facts:32},[10,10000]).op,4);
assert.equal(run(0,{event:2,facts:32,age:10},[10,10000]).op,5);
assert.equal(run(0,{event:2,facts:32},[10,3000]).op,0);
assert.equal(run(0,{event:10},[5,10,-1]).op,0);
assert.equal(run(0,{event:10},[0,10,4]).op,1);
assert.equal(run(1,{event:9},[0,0,0,1]).out[0],3);
assert.equal(run(3,{facts:0},[1]).op,0);
assert.equal(run(7,{},[5,9]).op,0);
assert.equal(run(10,{period:8},[2]).ready,13);
assert.equal(run(10,{ready:8},[2]).op,0);
assert.equal(run(10,{limit:1,used:1},[2]).op,0);
assert.equal(run(14,{event:4,facts:0}).op,0);
assert.equal(run(19,{event:9,facts:128}).op,41);
assert.equal(run(23,{event:6,health:99},[10000]).out[0],1);
assert.equal(run(29,{event:4,mode:4},[0,1]).out[0],39);
assert.equal(run(29,{event:4,mode:1,chance:2500}).op,0);
assert.equal(run(36,{},[2,1]).op,0);
assert.equal(run(37,{},[100]).out[0],100);
assert.equal(run(44,{event:9}).op,40);
// A shield may only absorb the part it has paid for. Hitpoint mode
// spends the same counter without protecting the receiver.
const shield = [0,0,-1,0,0,2,-1,5000,10000];
assert.deepEqual(run(6,{event:4,counter:10,damage:50},shield).out.slice(0,2),[0,40]);
assert.deepEqual(run(6,{event:4,counter:60,damage:50},shield).out.slice(0,2),[35,25]);
shield[5] = 1;
assert.deepEqual(run(6,{event:4,counter:60,damage:50},shield).out.slice(0,2),[35,50]);
assert.equal(run(37,{money:100},[-100]).out[0],-100);
assert.equal(run(37,{money:500},[100]).out[0],100);
assert.equal(run(37,{money:0},[0]).op,0);
assert.equal(run(43,{facts:4,mode:2},[1,256]).op,0);
assert.equal(run(43,{facts:512,mode:1},[0]).op,0);
assert.equal(run(43,{facts:512,mode:2},[1,256]).out[0],2);
assert.equal(run(43,{facts:516,mode:3},[1,256]).out[0],2);
assert.equal(run(43,{facts:4,mode:3},[1,256]).out[0],1);
assert.equal(run(99999).op,0);
header.setInt32(144,0,true);
header.setInt32(152,4,true);
on_decide(ptr,1);
assert.equal(header.getInt32(144,true),0);
console.log("PASS: 44 effectors, lifecycle, ordering, invalid data, no imports");
