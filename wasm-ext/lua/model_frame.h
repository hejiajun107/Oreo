// OreoFrame notification v1. Only object references and integers cross
// the simulation boundary. The renderer resolves each current pose locally.
#define OREO_FRAME_ID 205481457
IMPORT("send_notify") int oreo_notify(int64_t,int32_t,const void *,int32_t);

static int frame_opt(lua_State *L,const char *key,int fallback,int low,int high) {
    lua_getfield(L,3,key);
    lua_Integer value=luaL_optinteger(L,-1,fallback);
    lua_pop(L,1);
    if(value<low || value>high) luaL_error(L,"invalid model frame option %s",key);
    return (int)value;
}

// Copy the selected object handles so the caller can reuse its selection list.
static int model_frame(lua_State *L) {
    int list=lua_istable(L,1);
    lua_Integer n=list?luaL_len(L,1):1;
    luaL_argcheck(L,n>=0 && n<=256,1,"at most 256 objects");
    lua_createtable(L,(int)n,0);
    for(int i=1;i<=n;i++) {
        if(list) lua_rawgeti(L,1,i); else lua_pushvalue(L,1);
        lua_Integer id=luaL_checkinteger(L,-1);
        luaL_argcheck(L,id>0 && (id>>46)==0,1,"expected an object reference");
        lua_rawseti(L,-2,i);
    }
    return 1;
}

static int draw_model_frame(lua_State *L) {
    int64_t viewer=luaL_checkinteger(L,1);
    luaL_checktype(L,2,LUA_TTABLE);
    luaL_checktype(L,3,LUA_TTABLE);
    int scale=frame_opt(L,"scale",100,1,400);
    int x=frame_opt(L,"x",scale,1,400), y=frame_opt(L,"y",scale,1,400);
    int end=frame_opt(L,"to",0,0,400);
    int64_t data[32]={game_frame(),frame_opt(L,"frames",1,1,3600),x,y,
        frame_opt(L,"to_x",end?end:x,1,400),frame_opt(L,"to_y",end?end:y,1,400),
        frame_opt(L,"wave",0,-64,64),frame_opt(L,"period",32,4,512),
        frame_opt(L,"phase",0,-3600,3600),frame_opt(L,"speed",0,-360,360)};
    lua_Integer n=luaL_len(L,2);
    luaL_argcheck(L,n>=0 && n<=256,2,"at most 256 objects");
    int rc=0;
    for(int i=1;i<=n;i++) {
        int slot=10+(i-1)%22;
        lua_rawgeti(L,2,i);
        data[slot]=luaL_checkinteger(L,-1);
        lua_pop(L,1);
        luaL_argcheck(L,data[slot]>0 && (data[slot]>>46)==0,2,"bad object reference");
        if(slot==31 || i==n) {
            rc=oreo_notify(viewer,OREO_FRAME_ID,data,(slot+1)*8);
            if(rc) break;
        }
    }
    lua_pushinteger(L,rc);
    return 1;
}
