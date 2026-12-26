use pumpkin_data::packet::serverbound::play::SET_CREATIVE_MODE_SLOT;
use pumpkin_macros::java_packet;
use pumpkin_util::version::JavaMinecraftVersion;

use crate::{
    ServerPacket,
    codec::item_stack_seralizer::ItemStackSerializer,
    ser::{NetworkReadExt, ReadingError},
};

#[java_packet(SET_CREATIVE_MODE_SLOT)]
pub struct SSetCreativeSlot {
    pub slot: i16,
    pub clicked_item: ItemStackSerializer<'static>,
}

impl SSetCreativeSlot {
    #[must_use]
    pub const fn new(slot: i16, clicked_item: ItemStackSerializer<'static>) -> Self {
        Self { slot, clicked_item }
    }
}

impl<'a> ServerPacket<'a> for SSetCreativeSlot {
    fn read(mut read: &mut &'a [u8], version: &JavaMinecraftVersion) -> Result<Self, ReadingError> {
        let slot = if *version >= JavaMinecraftVersion::V_1_20_5 {
            read.get_u16_be()? as i16
        } else {
            read.get_i16_be()?
        };
        let clicked_item = if *version >= JavaMinecraftVersion::V_1_21_5 {
            ItemStackSerializer::read_length_prefixed_optional(&mut read)?
        } else {
            ItemStackSerializer::read(&mut read)?
        };
        Ok(Self { slot, clicked_item })
    }
}

impl crate::ClientPacket for SSetCreativeSlot {
    fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), crate::ser::WritingError> {
        use crate::ser::NetworkWriteExt;
        write.write_i16_be(self.slot)?;
        if *version >= JavaMinecraftVersion::V_1_21_5 {
            self.clicked_item
                .write_length_prefixed_with_version(&mut write, version)?;
        } else {
            self.clicked_item.write_with_version(&mut write, version)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::SSetCreativeSlot;
    use crate::{ClientPacket, ServerPacket, codec::item_stack_seralizer::ItemStackSerializer};
    use pumpkin_data::{
        data_component_impl::{CustomNameImpl, LoreImpl},
        item::Item,
        item_stack::ItemStack,
    };
    use pumpkin_util::{text::TextComponent, version::JavaMinecraftVersion};
    use std::borrow::Cow;

    /// A creative client sends the server's own items back when its inventory opens, and the server
    /// keeps what it reads: a name or lore lost here is gone from the item.
    #[test]
    fn an_item_sent_back_keeps_its_name_and_lore() {
        let name: TextComponent = serde_json::from_str(
            r#"{"text":"","italic":false,"extra":[{"text":"Pickaxe","color":"gold","bold":true}]}"#,
        )
        .unwrap();
        let line: TextComponent = serde_json::from_str(
            r#"{"text":"","italic":false,"extra":[{"text":"Level: ","color":"gray"},{"text":"12"}]}"#,
        )
        .unwrap();
        let mut stack = ItemStack::new(1, &Item::NETHERITE_PICKAXE);
        stack.set_data_component(CustomNameImpl { name: name.clone() });
        stack.set_lore(vec![line.clone()]);

        let version = JavaMinecraftVersion::V_26_3;
        let mut bytes = Vec::new();
        SSetCreativeSlot::new(36, ItemStackSerializer(Cow::Owned(stack)))
            .write_packet_data(&mut bytes, &version)
            .unwrap();
        let back = SSetCreativeSlot::read(&mut bytes.as_slice(), &version)
            .unwrap()
            .clicked_item
            .0
            .into_owned();

        assert_eq!(
            back.get_data_component::<CustomNameImpl>().unwrap().name,
            name
        );
        assert_eq!(
            back.get_data_component::<LoreImpl>().unwrap().lines,
            vec![line]
        );
    }
}
