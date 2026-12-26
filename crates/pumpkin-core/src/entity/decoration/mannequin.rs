use std::sync::Mutex;

use pumpkin_data::data_component_impl::{DataComponentImpl, ProfileImpl};
use pumpkin_data::tracked_data::mannequin;
use pumpkin_data::{damage::DamageType, item_stack::ItemStack};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::text::TextComponent;

use crate::entity::{Entity, EntityBase, living::LivingEntity};
use crate::server::Server;

/// A player's body without a player. It stands where it's put: nothing moves, pushes or hurts it.
pub struct MannequinEntity {
    living_entity: LivingEntity,
    profile: Mutex<ProfileImpl>,
}

impl MannequinEntity {
    pub fn new(entity: Entity) -> Self {
        Self {
            living_entity: LivingEntity::new(entity),
            profile: Mutex::new(ProfileImpl::default()),
        }
    }

    pub fn get_profile(&self) -> ProfileImpl {
        self.profile
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Whose skin it wears, or which texture of the client.
    pub fn set_profile(&self, profile: ProfileImpl) {
        self.get_entity()
            .set_synced_data(mannequin::PROFILE, profile.clone());
        *self
            .profile
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = profile;
    }

    /// The line below its name, "NPC" on clients that are told nothing. `None` leaves it out.
    pub fn set_description(&self, description: Option<TextComponent>) {
        self.get_entity()
            .set_synced_data(mannequin::DESCRIPTION, description);
    }
}

impl EntityBase for MannequinEntity {
    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        self.living_entity.write_custom_nbt(nbt);
        nbt.put("profile", self.get_profile().write_data());
        nbt.put_bool("immovable", true);
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        self.living_entity.read_custom_nbt(nbt);
        if let Some(profile) = nbt.get("profile").and_then(ProfileImpl::read_data) {
            self.set_profile(profile);
        }
    }

    fn tick(&self, _caller: &dyn EntityBase, _server: &Server) {}

    fn init_data_tracker(&self) {
        let entity = self.get_entity();
        // Every part of the skin, the second layer included.
        entity.set_synced_data(mannequin::PLAYER_MODE_CUSTOMISATION, 0x7Fu8);
        entity.set_synced_data(mannequin::IMMOVABLE, true);
        entity.set_synced_data(mannequin::DESCRIPTION, None::<TextComponent>);
    }

    fn get_entity(&self) -> &Entity {
        &self.living_entity.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        Some(&self.living_entity)
    }

    fn damage_with_context(
        &self,
        _caller: &dyn EntityBase,
        _amount: f32,
        _damage_type: DamageType,
        _position: Option<Vector3<f64>>,
        _source: Option<&dyn EntityBase>,
        _cause: Option<&dyn EntityBase>,
    ) -> bool {
        false
    }

    fn interact(
        &self,
        _player: &std::sync::Arc<crate::entity::player::Player>,
        _item_stack: &mut ItemStack,
    ) -> bool {
        true
    }

    fn is_pushable(&self) -> bool {
        false
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}
