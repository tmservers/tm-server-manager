use spacetimedb::{Table, table, table::TableInternal};

#[table(accessor=auto_inc,vis_private)]
struct AutoInc {
    #[primary_key]
    table_id: u32,
    current_id: u32,
}

pub trait TableAutoIncable {
    const TABLE_ID: u32;
}

pub(crate) trait AutoIncWrite {
    fn auto_inc<T: TableInternal>(&self) -> u32;
}

impl<Db: spacetimedb::CtxDbWrite> AutoIncWrite for Db {
    fn auto_inc<T: TableInternal>(&self) -> u32 {
        let table_id = table_id_from_trait::<T>();
        if let Some(mut table) = self.db().auto_inc().table_id().find(table_id) {
            table.current_id += 1;
            let current_id = table.current_id;
            self.db().auto_inc().table_id().update(table);
            current_id
        } else {
            self.db().auto_inc().insert(AutoInc {
                table_id,
                current_id: 1,
            });
            1
        }
    }
}

fn table_id_from_trait<T: TableInternal>() -> u32 {
    match T::TABLE_NAME {
        "tab_raw_server_config_v2" => 1,
        // Migrated leaderboards keep their ids, so every version of the table has to continue this counter.
        "tab_leaderboard_v3" => 2,
        _ => {
            log::error!("Table case not covered!");
            panic!()
        }
    }
}
