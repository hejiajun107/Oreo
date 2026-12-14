// Integer-only simulation bridge. Wire layouts follow wasm-ext/src/{lib,host,triggers}.rs.
#include <string.h>
IMPORT("has_kind") int has_kind(int,int);
IMPORT("name_of") int reverse_name(int,int,char*,int,int*);
IMPORT("find") int query_game(const void*,int,int64_t*,int,void*);
IMPORT("get_many") int read_game(const int64_t*,int,const int*,int,int64_t*,int*);
IMPORT("modify") int add_mod(int64_t,int,int,int64_t,int,int64_t,int,int64_t*);
IMPORT("unmodify") int del_mod(int64_t);
IMPORT("trigger_create") int create_trigger(const void*,int,int64_t*);
IMPORT("trigger_bind") int bind_trigger(int64_t,int64_t);
IMPORT("trigger_remove") int remove_trigger(int64_t);

static int kind_of(lua_State *L) {
    static const char *const names[] = {
        "TechnoType","Weapon","Warhead","Projectile","Anim","VoxelAnim","ParticleSystem",
        "SuperWeapon",NULL,NULL,NULL,"Country","TeamType",NULL,NULL,"Variable","Notify",
        NULL,"String","Property",NULL,"ActionKind",NULL,NULL,"ModuleEvent"
    };
    const char *s=luaL_checkstring(L,1);
    for (int k=0;k<25;k++) if (names[k] && !strcmp(names[k],s)) return k;
    return -1;
}
static int lookup(lua_State *L) {
    int k=kind_of(L);
    luaL_argcheck(L,k>=0,1,"unknown name kind");
    lua_pushinteger(L,name_id(L,k,2));
    return 1;
}
static int try_lookup(lua_State *L) {
    int k=kind_of(L), id=0;
    size_t n;
    const char *s=luaL_checklstring(L,2,&n);
    int rc=k<0 ? 4 : game_lookup(k,s,n,&id);
    return value_and_status(L,id,rc);
}
static int name_of(lua_State *L) {
    int k=kind_of(L), n=0, id=integer32(L,2);
    char name[1024];
    int rc=k<0 ? 4 : reverse_name(k,id,name,sizeof name,&n);
    if (!rc && n>sizeof name) rc=3;
    if (rc) lua_pushnil(L); else lua_pushlstring(L,name,n);
    lua_pushinteger(L,rc);
    return 2;
}
static int supported(lua_State *L) {
    lua_pushboolean(L,has_kind(integer32(L,1),integer32(L,2)));
    return 1;
}

typedef struct { int32_t flags,prop; int64_t value; } Filter;
typedef struct {
    int32_t scope,area;
    int64_t cell;
    int32_t radius,height;
    int64_t type,owner,viewpoint,after;
    int32_t count,reserved;
    Filter filters[16];
} Query;
_Static_assert(offsetof(Query,filters)==64 && sizeof(Filter)==16,"Query ABI");
static int64_t array_int(lua_State *L,int at,int index) {
    lua_rawgeti(L,at,index);
    int64_t v=luaL_checkinteger(L,-1);
    lua_pop(L,1);
    return v;
}
static int query(lua_State *L) {
    Query q={.scope=integer32(L,1),.area=integer32(L,2),.cell=luaL_checkinteger(L,3),
        .radius=integer32(L,4),.height=integer32(L,5),.type=luaL_checkinteger(L,6),
        .owner=luaL_checkinteger(L,7),.viewpoint=luaL_checkinteger(L,8),.after=luaL_checkinteger(L,9)};
    int limit=integer32(L,10);
    if (limit<1 || limit>256 || q.scope<0 || q.scope>8 || q.area<0 || q.area>2 ||
        q.radius<0 || q.height<0 || q.after<0) return luaL_error(L,"invalid find options");
    luaL_checktype(L,11,LUA_TTABLE);
    q.count=lua_rawlen(L,11);
    if (q.count>16) return luaL_error(L,"at most 16 clauses");
    static const char *const ops[]={"==","!=","<","<=",">",">=",NULL};
    for (int i=0;i<q.count;i++) {
        lua_rawgeti(L,11,i+1);
        luaL_checktype(L,-1,LUA_TTABLE);
        lua_rawgeti(L,-1,1);
        q.filters[i].prop=name_id(L,19,-1);
        lua_pop(L,1);
        lua_rawgeti(L,-1,2);
        q.filters[i].flags=luaL_checkoption(L,-1,NULL,ops)<<8;
        lua_pop(L,1);
        q.filters[i].value=array_int(L,-1,3);
        lua_pop(L,1);
    }
    int64_t ids[256];
    struct { int32_t count,reserved; int64_t next; } page={0};
    int rc=query_game(&q,64+16*q.count,ids,limit,&page);
    lua_createtable(L,page.count,0);
    for (int i=0;!rc && i<page.count;i++) {
        lua_pushinteger(L,ids[i]);
        lua_rawseti(L,-2,i+1);
    }
    lua_pushinteger(L,page.next);
    lua_pushinteger(L,rc);
    return 3;
}
static int get_many(lua_State *L) {
    luaL_checktype(L,1,LUA_TTABLE);
    luaL_checktype(L,2,LUA_TTABLE);
    int n=lua_rawlen(L,1), m=lua_rawlen(L,2), count=0;
    if (n>256 || m<1 || m>16) return luaL_error(L,"expected up to 256 refs and 1..16 properties");
    int64_t refs[256], values[4096];
    int props[16];
    for (int i=0;i<n;i++) refs[i]=array_int(L,1,i+1);
    for (int j=0;j<m;j++) {
        lua_rawgeti(L,2,j+1);
        props[j]=name_id(L,19,-1);
        lua_pop(L,1);
    }
    int rc=read_game(refs,n,props,m,values,&count);
    lua_createtable(L,n,0);
    for (int i=0;i<n && (i+1)*m<=count;i++) {
        lua_createtable(L,m,0);
        for (int j=0;j<m;j++) {
            lua_pushinteger(L,values[i*m+j]);
            lua_rawseti(L,-2,j+1);
        }
        lua_rawseti(L,-2,i+1);
    }
    lua_pushinteger(L,rc);
    return 2;
}
static int modify(lua_State *L) {
    static const char *const ops[]={"add","multiply","override",NULL};
    int64_t h=0;
    int rc=add_mod(luaL_checkinteger(L,1),name_id(L,19,2),luaL_checkoption(L,3,NULL,ops),
        luaL_checkinteger(L,4),integer32(L,5),luaL_optinteger(L,6,0),lua_isnoneornil(L,7)?0:integer32(L,7),&h);
    return value_and_status(L,h,rc);
}
static int unmodify(lua_State *L) {
    lua_pushinteger(L,del_mod(luaL_checkinteger(L,1)));
    return 1;
}
typedef struct {
    int32_t key,kind;
    int64_t trigger,holder,subject,other,house,projectile,modifier,cell,value,value2;
    int32_t id,frame,x,y,z,args,target,pad;
} Event;
_Static_assert(sizeof(Event)==120,"EventRecord ABI");
// The build locates this initialized, aligned data segment to declare vera.delivery.
__attribute__((used)) static unsigned char delivery[120*64] __attribute__((aligned(8))) =
    { "OREO_LUA_EVENT_BUFFER_V1" };

static int subscribe(lua_State *L) {
    int32_t def[36]={0};
    int64_t handle=0, target=luaL_checkinteger(L,2);
    def[2]=2; def[3]=7; def[5]=-1; def[6]=1; def[7]=1;
    def[8]=integer32(L,1); def[10]=integer32(L,3); def[11]=-1;
    def[16]=1036; def[18]=1;
    int rc=create_trigger(def,sizeof def,&handle);
    if (!rc && target) {
        rc=bind_trigger(handle,target);
        if (rc) remove_trigger(handle);
    }
    return value_and_status(L,handle,rc);
}
static int unsubscribe(lua_State *L) {
    lua_pushinteger(L,remove_trigger(luaL_checkinteger(L,1)));
    return 1;
}
__attribute__((export_name("on_events")))
void events(const Event *items,int count) {
    if ((const void*)items!=delivery || count<0 || count>64) __builtin_trap();
    lua_State *L=state;
    for (int i=0;i<count;i++) {
        const Event *e=items+i;
        lua_getfield(L,LUA_REGISTRYINDEX,"oreo_dispatch");
        lua_createtable(L,0,18);
#define PUSH(k) lua_pushinteger(L,e->k); lua_setfield(L,-2,#k)
        PUSH(kind); PUSH(trigger); PUSH(holder); PUSH(subject); PUSH(other); PUSH(house);
        PUSH(projectile); PUSH(modifier); PUSH(cell); PUSH(value); PUSH(value2);
        PUSH(id); PUSH(frame); PUSH(x); PUSH(y); PUSH(z); PUSH(args); PUSH(target);
#undef PUSH
        lua_call(L,1,0);
    }
}
