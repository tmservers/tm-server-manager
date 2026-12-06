use tm_server_types::{
    base::{MapInfo, PlayerInfo, account_id_to_login},
    config::ServerConfigV2,
    method::{DriverCall, DriverCommand, MethodCall, MethodError, MethodResponse},
};

use crate::{ClientError, TrackmaniaServer};

/// Tags the answers of the modescript to the pause methods.
const PAUSE_RESPONSE_ID: &str = "tm-server-controller";

#[allow(async_fn_in_trait)]
pub trait ModeScriptMethodsXmlRpc {
    async fn enable_mode_script_callbacks(&self, enable: bool) -> Result<bool, ClientError>;
    async fn get_callbacks_list(&self) -> Result<bool, ClientError>;
    // async fn get_callbacks_list_enabled(&self) -> Result<bool, ClientError>;
    async fn get_callbacks_list_disabled(&self) -> Result<bool, ClientError>;
    /* async fn block_callbacks(&self, enable: bool) -> Result<bool, ClientError>;
    async fn unblock_callbacks(&self, enable: bool) -> Result<bool, ClientError>;
    async fn get_callback_help(&self, enable: bool) -> Result<bool, ClientError>;
    async fn get_methods_list(&self, enable: bool) -> Result<bool, ClientError>;
    async fn get_method_help(&self, enable: bool) -> Result<bool, ClientError>;
    async fn get_doscumentation(&self, enable: bool) -> Result<bool, ClientError>;
    async fn set_api_version(&self, enable: bool) -> Result<bool, ClientError>;
    async fn get_api_version(&self, enable: bool) -> Result<bool, ClientError>;
    async fn get_all_api_versions(&self, enable: bool) -> Result<bool, ClientError>; */
    async fn get_player_list(&self) -> Result<Vec<PlayerInfo>, ClientError>;
    async fn ui_modules_get_properties(&self) -> Result<String, ClientError>;
    async fn set_player_points(
        &self,
        login: String,
        match_points: u32,
    ) -> Result<bool, ClientError>;

    /// Pauses the match or ends the pause, if the mode can pause. The modescript answers
    /// with `Maniaplanet.Pause.Status`.
    async fn pause_set_active(&self, active: bool) -> Result<bool, ClientError>;

    /// Asks the modescript for `Maniaplanet.Pause.Status`.
    async fn pause_get_status(&self) -> Result<bool, ClientError>;

    /// Sends commands of the mode driver in order.
    /// Stops at the first command that fails so later commands (like the `Continue`)
    /// are never applied without the ones before them.
    async fn driver_commands(&self, commands: &[DriverCommand]) -> Result<(), ClientError>;
}

impl ModeScriptMethodsXmlRpc for TrackmaniaServer {
    ///Enable or disable mode script callbacks.
    async fn enable_mode_script_callbacks(&self, enable: bool) -> Result<bool, ClientError> {
        self.call(
            "TriggerModeScriptEventArray",
            (
                "XmlRpc.EnableCallbacks",
                if enable { ["true"] } else { ["false"] },
            ),
        )
        .await
    }

    async fn get_callbacks_list(&self) -> Result<bool, ClientError> {
        self.call(
            "TriggerModeScriptEventArray",
            ("XmlRpc.GetCallbacksList", ["hmmge"]),
        )
        .await
    }

    /* async fn get_callbacks_list_enabled(&self) -> Result<bool, ClientError> {
        todo!()
    } */

    async fn get_callbacks_list_disabled(&self) -> Result<bool, ClientError> {
        self.call(
            "TriggerModeScriptEventArray",
            ("XmlRpc.GetCallbacksList_Disabled", ["jaaaa"]),
        )
        .await
    }

    /* async fn block_callbacks(&self, enable: bool) -> Result<bool, ClientError> {
        todo!()
    }

    async fn unblock_callbacks(&self, enable: bool) -> Result<bool, ClientError> {
        todo!()
    }

    async fn get_callback_help(&self, enable: bool) -> Result<bool, ClientError> {
        todo!()
    }

    async fn get_methods_list(&self, enable: bool) -> Result<bool, ClientError> {
        todo!()
    }

    async fn get_method_help(&self, enable: bool) -> Result<bool, ClientError> {
        todo!()
    }

    async fn get_doscumentation(&self, enable: bool) -> Result<bool, ClientError> {
        todo!()
    }

    async fn set_api_version(&self, enable: bool) -> Result<bool, ClientError> {
        todo!()
    }

    async fn get_api_version(&self, enable: bool) -> Result<bool, ClientError> {
        todo!()
    }

    async fn get_all_api_versions(&self, enable: bool) -> Result<bool, ClientError> {
        /* self.call(
            "TriggerModeScriptEventArray",
            ("XmlRpc.GetAllApiVersions", [""]),
        ) */
        todo!()
    } */

    async fn get_player_list(&self) -> Result<Vec<PlayerInfo>, ClientError> {
        self.call("GetPlayerList", (1000, 0)).await
    }

    async fn ui_modules_get_properties(&self) -> Result<String, ClientError> {
        self.call(
            "TriggerModeScriptEventArray",
            ("Common.UIModules.GetProperties", ["isthisaid?"]),
        )
        .await
    }

    async fn set_player_points(
        &self,
        player: String,
        match_points: u32,
    ) -> Result<bool, ClientError> {
        self.call(
            "TriggerModeScriptEventArray",
            (
                "Trackmania.SetPlayerPoints",
                [
                    &player,                   //&lt; Login of the player to update
                    "", //&lt; The round points, use an empty string to not update.
                    "", //&lt; The map points, use an empty string to not update.
                    &match_points.to_string(), //&lt; The match points, use an empty string to not update.
                ],
            ),
        )
        .await
    }

    async fn pause_set_active(&self, active: bool) -> Result<bool, ClientError> {
        self.call(
            "TriggerModeScriptEventArray",
            (
                "Maniaplanet.Pause.SetActive",
                [if active { "true" } else { "false" }, PAUSE_RESPONSE_ID],
            ),
        )
        .await
    }

    async fn pause_get_status(&self) -> Result<bool, ClientError> {
        self.call(
            "TriggerModeScriptEventArray",
            ("Maniaplanet.Pause.GetStatus", [PAUSE_RESPONSE_ID]),
        )
        .await
    }

    async fn driver_commands(&self, commands: &[DriverCommand]) -> Result<(), ClientError> {
        for command in commands {
            let _: bool = match command.call() {
                DriverCall::ModeScript { method, params } => {
                    self.call("TriggerModeScriptEventArray", (method, params))
                        .await?
                }
                DriverCall::NextMap => self.next_map().await?,
                DriverCall::ChatSendServerMessage(message) => {
                    self.chat_send_server_massage(message).await?
                }
                DriverCall::SetNextMapIdent(uid) => self.call("SetNextMapIdent", uid).await?,
            };
        }
        Ok(())
    }
}

#[allow(async_fn_in_trait)]
pub trait XmlRpcMethods {
    async fn kick(
        &self,
        account_id: impl Into<String>,
        message: impl Into<String>,
    ) -> Result<bool, ClientError>;

    async fn add_guest(&self, player: &str) -> Result<bool, ClientError>;

    async fn enable_callbacks(&self, enable: bool) -> Result<bool, ClientError>;

    async fn authenticate(
        &self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<bool, ClientError>;

    async fn auto_save_replays(&self, enable: bool) -> Result<bool, ClientError>;

    async fn is_auto_save_replays_enabled(&self) -> Result<bool, ClientError>;

    async fn save_current_replay(&self, path: &str) -> Result<bool, ClientError>;

    async fn write_file(&self, path: &str, content: Vec<u8>) -> Result<bool, ClientError>;

    async fn load_match_settings(&self, path: &str) -> Result<i32, ClientError>;

    async fn chat_send_server_massage(
        &self,
        message: impl Into<String>,
    ) -> Result<bool, ClientError>;

    async fn chat_manual_routing(
        &self,
        enable: bool,
        auto_forward: bool,
    ) -> Result<bool, ClientError>;

    async fn chat_send_to_account(
        &self,
        message: impl Into<String>,
        receivers: Vec<String>,
    ) -> Result<bool, ClientError>;

    async fn restart_map(&self) -> Result<bool, ClientError>;

    async fn next_map(&self) -> Result<bool, ClientError>;

    async fn add_map(&self, map_file: impl Into<String>) -> Result<bool, ClientError>;

    async fn remove_map(&self, map_file: impl Into<String>) -> Result<bool, ClientError>;

    async fn get_map_list(&self, max: i32, start: i32) -> Result<Vec<MapInfo>, ClientError>;

    async fn connect_fake_player(&self) -> Result<String, ClientError>;

    async fn send_display_manialink_page(
        &self,
        content: &str,
        timeout: i32,
        hide_on_click: bool,
    ) -> Result<bool, ClientError>;

    async fn send_open_link_to_account(
        &self,
        account_id: impl Into<String>,
        link: impl Into<String>,
        link_type: i32,
    ) -> Result<bool, ClientError>;

    // Make receivers more generic with: <T: Iterator<Item = impl for<'a> Into<&'a str>>>
    // Because its option there is a type inference issue sadly
    async fn chat_forward_to_account(
        &self,
        message: impl Into<String>,
        sender: impl Into<String>,
        receivers: Option<Vec<String>>,
    ) -> Result<bool, ClientError>;

    async fn set_script_name(&self, name: impl Into<String>) -> Result<bool, ClientError>;
    async fn set_mode_script_settings(&self, settings: ServerConfigV2)
    -> Result<bool, ClientError>;

    async fn insert_map_list(&self, maps: Vec<String>) -> Result<i32, ClientError>;

    async fn force_spectator(
        &self,
        account_id: impl Into<String>,
        mode: u8,
    ) -> Result<bool, ClientError>;
}

impl XmlRpcMethods for TrackmaniaServer {
    /// Kicks the player with the specified account_id from the server.
    async fn kick(
        &self,
        account_id: impl Into<String>,
        message: impl Into<String>,
    ) -> Result<bool, ClientError> {
        let login = account_id_to_login(&account_id.into());
        self.call("Kick", (login, message.into())).await
    }

    /// Mode:
    /// 0: User Selectable, 1: Spactator, 2: Player, 3: UserSelectable
    async fn force_spectator(
        &self,
        account_id: impl Into<String>,
        mode: u8,
    ) -> Result<bool, ClientError> {
        let login = account_id_to_login(&account_id.into());
        self.call("ForceSpectator", (login, mode as i32)).await
    }

    async fn add_guest(&self, login: &str) -> Result<bool, ClientError> {
        self.call("AddGuest", login).await
    }

    async fn auto_save_replays(&self, enable: bool) -> Result<bool, ClientError> {
        self.call("AutoSaveReplays", enable).await
    }

    async fn is_auto_save_replays_enabled(&self) -> Result<bool, ClientError> {
        self.call("IsAutoSaveReplaysEnabled", ()).await
    }

    async fn save_current_replay(&self, path: &str) -> Result<bool, ClientError> {
        self.call("SaveCurrentReplay", path).await
    }

    async fn write_file(&self, path: &str, content: Vec<u8>) -> Result<bool, ClientError> {
        self.call("WriteFile", (path, content)).await
    }

    /// Returns the count of maps loaded in the playlist if it successds.
    async fn load_match_settings(&self, path: &str) -> Result<i32, ClientError> {
        self.call("LoadMatchSettings", path).await
    }

    async fn chat_send_server_massage(
        &self,
        message: impl Into<String>,
    ) -> Result<bool, ClientError> {
        self.call("ChatSendServerMessage", message.into()).await
    }

    async fn insert_map_list(&self, map_uids: Vec<String>) -> Result<i32, ClientError> {
        self.call(
            "InsertMapList",
            map_uids
                .into_iter()
                .map(|m| m + ".Map.Gbx")
                .collect::<Vec<_>>(),
        )
        .await
    }

    async fn add_map(&self, map_file: impl Into<String>) -> Result<bool, ClientError> {
        self.call("AddMap", map_file.into()).await
    }

    async fn get_map_list(&self, max: i32, start: i32) -> Result<Vec<MapInfo>, ClientError> {
        self.call("GetMapList", (max, start)).await
    }

    async fn remove_map(&self, map_file: impl Into<String>) -> Result<bool, ClientError> {
        self.call("RemoveMap", map_file.into()).await
    }

    async fn restart_map(&self) -> Result<bool, ClientError> {
        self.call("RestartMap", ()).await
    }

    async fn next_map(&self) -> Result<bool, ClientError> {
        self.call("NextMap", ()).await
    }

    async fn connect_fake_player(&self) -> Result<String, ClientError> {
        self.call("ConnectFakePlayer", ()).await
    }

    async fn send_display_manialink_page(
        &self,
        content: &str,
        timeout: i32,
        hide_on_click: bool,
    ) -> Result<bool, ClientError> {
        self.call(
            "SendDisplayManialinkPage",
            (content, timeout, hide_on_click),
        )
        .await
    }

    /// Link type can be 0 for external browser and 1 for the internal browser
    async fn send_open_link_to_account(
        &self,
        account: impl Into<String>,
        link: impl Into<String>,
        link_type: i32,
    ) -> Result<bool, ClientError> {
        self.call(
            "SendOpenLinkToLogin",
            (account_id_to_login(&account.into()), link.into(), link_type),
        )
        .await
    }

    async fn chat_manual_routing(
        &self,
        enable: bool,
        auto_forward: bool,
    ) -> Result<bool, ClientError> {
        self.call("ChatEnableManualRouting", (enable, auto_forward))
            .await
    }

    async fn chat_forward_to_account(
        &self,
        message: impl Into<String>,
        sender: impl Into<String>,
        receivers: Option<Vec<String>>,
    ) -> Result<bool, ClientError> {
        self.call(
            "ChatForwardToLogin",
            (
                message.into(),
                account_id_to_login(&sender.into()),
                match receivers {
                    Some(dest) => {
                        let mut players = String::new();
                        for player in dest {
                            players += &account_id_to_login(&player);
                            players += ",";
                        }
                        players
                    }
                    None => String::new(),
                },
            ),
        )
        .await
    }

    async fn chat_send_to_account(
        &self,
        message: impl Into<String>,
        receivers: Vec<String>,
    ) -> Result<bool, ClientError> {
        self.call(
            "ChatSendToLogin",
            (message.into(), {
                let mut players = String::new();
                for player in receivers {
                    players += &account_id_to_login(&player);
                    players += ",";
                }
                players
            }),
        )
        .await
    }

    async fn enable_callbacks(&self, enable: bool) -> Result<bool, ClientError> {
        self.call("EnableCallbacks", enable).await
    }

    async fn authenticate(
        &self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<bool, ClientError> {
        self.call("Authenticate", (username.into(), password.into()))
            .await
    }

    async fn set_mode_script_settings(
        &self,
        settings: ServerConfigV2,
    ) -> Result<bool, ClientError> {
        self.call("SetModeScriptSettings", settings.get_mode_settings_struct())
            .await
    }

    async fn set_script_name(&self, name: impl Into<String>) -> Result<bool, ClientError> {
        self.call("SetScriptName", name.into()).await
    }
}

pub(crate) trait TypeMethodCall {
    async fn call_with_server(self, server: &TrackmaniaServer) -> MethodResponse;
}

impl TypeMethodCall for MethodCall {
    async fn call_with_server(self, server: &TrackmaniaServer) -> MethodResponse {
        match self {
            /* MethodCall::ListMethods => todo!(),
            MethodCall::MethodSignature(_) => todo!(),
            MethodCall::MethodHelp(_) => todo!(), */
            MethodCall::ChatSendServerMessage(msg) => {
                match server.chat_send_server_massage(&msg).await {
                    Ok(_) => MethodResponse::Success,
                    Err(err) => err.into(),
                }
            }
            /* MethodCall::ChatSendServerMessageToUser(chat_send_server_message_to_user_args) => {
                           todo!()
                       }
                       MethodCall::ChatSend(msg) =>
                       /*  server.chat_send(msg).await */
                       {
                           todo!()
                       }
                       MethodCall::ChatSendToUser(chat_send_to_user_args) => todo!(),
                       MethodCall::Kick(kick_args) => todo!(),
                       MethodCall::Ban(ban_args) => todo!(),
                       MethodCall::UnBan(_) => todo!(),
                       MethodCall::Ignore(_) => todo!(),
                       MethodCall::UnIgnore(_) => todo!(),
                       MethodCall::SendToServerAfterMatchEnd(_) => todo!(),
                       MethodCall::GetMethodsList => todo!(),
            */
            MethodCall::PauseSetActive(active) => match server.pause_set_active(active).await {
                Ok(_) => MethodResponse::Success,
                Err(err) => err.into(),
            },
            _ => unimplemented!(),
        }
    }
}

impl From<ClientError> for MethodResponse {
    fn from(value: ClientError) -> Self {
        match value {
            ClientError::Fault { fault } => MethodResponse::Error(MethodError {
                code: fault.code(),
                message: fault.string().into(),
            }),
            ClientError::RPC { error } => MethodResponse::RpcError(error.to_string()),
            ClientError::Incomplete => MethodResponse::RpcError("Incomplete".into()),
            ClientError::Connection { error } => MethodResponse::RpcError(error),
            ClientError::Disconnected => {
                MethodResponse::RpcError("not connected to the Trackmania server".into())
            }
        }
    }
}
