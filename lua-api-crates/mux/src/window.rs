use super::*;
use parking_lot::{MappedRwLockReadGuard, MappedRwLockWriteGuard};

#[derive(Clone, Copy, Debug)]
pub struct MuxWindow(pub WindowId);

impl MuxWindow {
    pub fn resolve<'a>(
        &self,
        mux: &'a Arc<Mux>,
    ) -> mlua::Result<MappedRwLockReadGuard<'a, Window>> {
        mux.get_window(self.0)
            .ok_or_else(|| mlua::Error::external(format!("window id {} not found in mux", self.0)))
    }

    pub fn resolve_mut<'a>(
        &self,
        mux: &'a Arc<Mux>,
    ) -> mlua::Result<MappedRwLockWriteGuard<'a, Window>> {
        mux.get_window_mut(self.0)
            .ok_or_else(|| mlua::Error::external(format!("window id {} not found in mux", self.0)))
    }
}

impl UserData for MuxWindow {
    fn add_methods<'lua, M: UserDataMethods<'lua, Self>>(methods: &mut M) {
        methods.add_meta_method(mlua::MetaMethod::ToString, |_, this, _: ()| {
            Ok(format!(
                "MuxWindow(mux_window_id:{}, pid:{})",
                this.0,
                unsafe { libc::getpid() }
            ))
        });
        methods.add_method("window_id", |_, this, _: ()| Ok(this.0));
        methods.add_async_method("gui_window", |lua, this, _: ()| async move {
            // Weakly bound to the gui module; mux cannot hard-depend
            // on wezterm-gui, but we can runtime resolve the appropriate module
            let wezterm_mod = get_or_create_module(lua, "wezterm")
                .map_err(|err| mlua::Error::external(format!("{err:#}")))?;
            let gui: mlua::Table = wezterm_mod.get("gui")?;
            let func: mlua::Function = gui.get("gui_window_for_mux_window")?;
            func.call_async::<_, mlua::Value>(this.0).await
        });
        methods.add_method("get_workspace", |_, this, _: ()| {
            let mux = get_mux()?;
            let window = this.resolve(&mux)?;
            Ok(window.get_workspace().to_string())
        });
        methods.add_method("set_workspace", |_, this, new_name: String| {
            let mux = get_mux()?;
            let mut window = this.resolve_mut(&mux)?;
            Ok(window.set_workspace(&new_name))
        });
        methods.add_async_method("spawn_tab", |_, this, spawn: SpawnTab| async move {
            spawn.spawn(this).await
        });
        methods.add_method("get_title", |_, this, _: ()| {
            let mux = get_mux()?;
            let window = this.resolve(&mux)?;
            Ok(window.get_title().to_string())
        });
        methods.add_method("set_title", |_, this, title: String| {
            let mux = get_mux()?;
            let mut window = this.resolve_mut(&mux)?;
            Ok(window.set_title(&title))
        });
        methods.add_method("tabs", |_, this, _: ()| {
            let mux = get_mux()?;
            let window = this.resolve(&mux)?;
            Ok(window
                .iter_tabs()
                .map(|tab| MuxTab(tab.tab_id()))
                .collect::<Vec<MuxTab>>())
        });
        methods.add_method("tabs_with_info", |lua, this, _: ()| {
            let mux = get_mux()?;
            let window = this.resolve(&mux)?;
            let result = lua.create_table()?;
            let active_tab_idx = window.get_active_tab_idx();
            for (index, tab) in window.iter_tabs().enumerate() {
                let info = MuxTabInfo {
                    index,
                    is_active: index == active_tab_idx,
                };
                let info = luahelper::dynamic_to_lua_value(lua, info.to_dynamic())?;
                match &info {
                    LuaValue::Table(t) => {
                        t.set("tab", MuxTab(tab.tab_id()))?;
                    }
                    _ => {}
                }
                result.set(index + 1, info)?;
            }
            Ok(result)
        });
        methods.add_method("active_tab", |_, this, _: ()| {
            let mux = get_mux()?;
            let window = this.resolve(&mux)?;
            Ok(window.get_active_tab().map(|tab| MuxTab(tab.tab_id())))
        });
        methods.add_method("active_pane", |_, this, _: ()| {
            let mux = get_mux()?;
            let window = this.resolve(&mux)?;
            Ok(window
                .get_active_tab()
                .and_then(|tab| tab.get_active_pane().map(|pane| MuxPane(pane.pane_id()))))
        });
        methods.add_method("tab_groups", |lua, this, _: ()| {
            let mux = get_mux()?;
            let window = this.resolve(&mux)?;
            let result = lua.create_table()?;
            for (idx, group) in window.ordered_groups().into_iter().enumerate() {
                let tbl = lua.create_table()?;
                let tab_ids = window.group_tab_ids(&group.id);
                let bounds = window.group_bounds(&group.id);
                tbl.set("id", group.id)?;
                tbl.set("title", group.title)?;
                tbl.set("color", group.color)?;
                tbl.set("collapsed", group.collapsed)?;
                tbl.set("tab_count", tab_ids.len())?;
                tbl.set("tab_ids", tab_ids)?;
                if let Some((start, end)) = bounds {
                    tbl.set("first_index", start)?;
                    tbl.set("last_index", end.saturating_sub(1))?;
                }
                result.set(idx + 1, tbl)?;
            }
            Ok(result)
        });
        methods.add_method("get_tab_group", |lua, this, group_id: String| {
            let mux = get_mux()?;
            let window = this.resolve(&mux)?;
            let Some(group) = window.get_group(&group_id) else {
                return Ok(mlua::Value::Nil);
            };
            let tbl = lua.create_table()?;
            let tab_ids = window.group_tab_ids(&group.id);
            let bounds = window.group_bounds(&group.id);
            tbl.set("id", group.id)?;
            tbl.set("title", group.title)?;
            tbl.set("color", group.color)?;
            tbl.set("collapsed", group.collapsed)?;
            tbl.set("tab_count", tab_ids.len())?;
            tbl.set("tab_ids", tab_ids)?;
            if let Some((start, end)) = bounds {
                tbl.set("first_index", start)?;
                tbl.set("last_index", end.saturating_sub(1))?;
            }
            Ok(mlua::Value::Table(tbl))
        });
        methods.add_method(
            "create_tab_group",
            |lua, this, (tab_ids, title, color): (Vec<TabId>, Option<String>, String)| {
                let mux = get_mux()?;
                let group = mux
                    .create_tab_group(this.0, &tab_ids, title.unwrap_or_default(), color)
                    .map_err(mlua::Error::external)?;
                let tbl = lua.create_table()?;
                tbl.set("id", group.id)?;
                tbl.set("title", group.title)?;
                tbl.set("color", group.color)?;
                tbl.set("collapsed", group.collapsed)?;
                Ok(tbl)
            },
        );
        methods.add_method(
            "update_tab_group",
            |lua, this, (group_id, opts): (String, mlua::Table)| {
                let mux = get_mux()?;
                let title: Option<String> = opts.get("title").ok();
                let color: Option<String> = opts.get("color").ok();
                let group = mux
                    .update_tab_group(this.0, &group_id, title, color)
                    .map_err(mlua::Error::external)?;
                let tbl = lua.create_table()?;
                tbl.set("id", group.id)?;
                tbl.set("title", group.title)?;
                tbl.set("color", group.color)?;
                tbl.set("collapsed", group.collapsed)?;
                Ok(tbl)
            },
        );
        methods.add_method(
            "set_tab_group_collapsed",
            |_, this, (group_id, collapsed): (String, bool)| {
                let mux = get_mux()?;
                mux.set_tab_group_collapsed(this.0, &group_id, collapsed)
                    .map_err(mlua::Error::external)
            },
        );
        methods.add_method("ungroup_tabs", |_, this, group_id: String| {
            let mux = get_mux()?;
            mux.ungroup_tabs(this.0, &group_id)
                .map_err(mlua::Error::external)
        });
        methods.add_method("close_tab_group", |_, this, group_id: String| {
            let mux = get_mux()?;
            mux.close_tab_group(this.0, &group_id)
                .map_err(mlua::Error::external)
        });
        methods.add_method("move_group_to_new_window", |_, this, group_id: String| {
            let mux = get_mux()?;
            let new_wid = mux
                .move_group_to_new_window(this.0, &group_id)
                .map_err(mlua::Error::external)?;
            Ok(new_wid.map(MuxWindow))
        });
        methods.add_method("closed_history_count", |_, _this, _: ()| {
            let mux = get_mux()?;
            Ok(mux.closed_history_count())
        });
        methods.add_method("closed_history_list", |lua, _this, _: ()| {
            let mux = get_mux()?;
            let list = mux.closed_history_list();
            let result = lua.create_table()?;
            for (idx, item) in list.into_iter().enumerate() {
                let tbl = lua.create_table()?;
                tbl.set("id", item.id)?;
                tbl.set("kind", item.kind)?;
                tbl.set("closed_at", item.closed_at)?;
                tbl.set("reason", item.reason)?;
                tbl.set("tabs", item.tabs)?;
                tbl.set("summary", item.summary)?;
                result.set(idx + 1, tbl)?;
            }
            Ok(result)
        });
        methods.add_async_method("reopen_closed", |lua, this, _: ()| async move {
            let mux = get_mux()?;
            let outcome = mux
                .reopen_closed_into_window(this.0)
                .await
                .map_err(|err| mlua::Error::external(format!("{err:#}")))?;
            let tbl = lua.create_table()?;
            tbl.set("kind", outcome.kind)?;
            tbl.set("tabs", outcome.tabs)?;
            tbl.set("panes", outcome.panes)?;
            tbl.set("failed", outcome.failed)?;
            tbl.set("failed_panes", outcome.failed_panes)?;
            tbl.set("new_window", outcome.new_window)?;
            tbl.set("replaced_empty_tab", outcome.replaced_empty_tab)?;
            if let Some(wid) = outcome.window_id {
                tbl.set("window_id", wid)?;
            }
            tbl.set("remaining", outcome.remaining)?;
            Ok(tbl)
        });
        methods.add_async_method(
            "reopen_closed_by_id",
            |lua, this, entry_id: String| async move {
                let mux = get_mux()?;
                let outcome = mux
                    .reopen_closed_by_id_into_window(this.0, &entry_id)
                    .await
                    .map_err(|err| mlua::Error::external(format!("{err:#}")))?;
                let tbl = lua.create_table()?;
                tbl.set("kind", outcome.kind)?;
                tbl.set("tabs", outcome.tabs)?;
                tbl.set("panes", outcome.panes)?;
                tbl.set("failed", outcome.failed)?;
                tbl.set("failed_panes", outcome.failed_panes)?;
                tbl.set("new_window", outcome.new_window)?;
                tbl.set("replaced_empty_tab", outcome.replaced_empty_tab)?;
                if let Some(wid) = outcome.window_id {
                    tbl.set("window_id", wid)?;
                }
                tbl.set("remaining", outcome.remaining)?;
                Ok(tbl)
            },
        );
    }
}
