//! Named contact lists (groups) of one account (docs/DECISIONS.md ADR-013), in `contact-lists.json` of its data
//! directory. A member is a saved contact (by id, so it follows the person's addresses) or a plain address. The file
//! is the `{version, items}` layout of the other stores: read under the file lock every time, written atomically, set
//! aside as `.corrupt` when unparseable.

use pmb_core::contact_text::{clean_contact_text, fold_text, normalize_contact_address};
use pmb_core::js::{now_iso, utf16_len};
use pmb_core::types::ProtonMailConfig;
use pmb_core::vcard::CONTACT_NAME_MAX;
use serde::{Deserialize, Serialize};

use crate::error::{Result, ServiceError};
use crate::store::{Items, ItemsFile};

pub const MAX_LISTS: usize = 500;
/// Proton refuses a message with more than 100 recipients; a list send in bcc mode is one message.
pub const MAX_MEMBERS: usize = 100;
pub const LIST_NAME_MAX: usize = 100;
pub const LIST_DESCRIPTION_MAX: usize = 500;
const SOURCE: &str = "ContactListService";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ListMember {
    Contact {
        #[serde(rename = "contactId")]
        contact_id: String,
    },
    Address {
        address: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
}

impl ListMember {
    /// What identifies the member in the list: the contact id, or the lowercased address.
    fn key(&self) -> &str {
        match self {
            Self::Contact { contact_id } => contact_id,
            Self::Address { address, .. } => address,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContactList {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub members: Vec<ListMember>,
    pub created_at: String,
    pub updated_at: String,
}

/// A change to a list. `description: Some(None)` clears it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListUpdate {
    pub name: Option<String>,
    pub description: Option<Option<String>>,
    pub add_members: Vec<ListMember>,
    /// Contact ids or addresses.
    pub remove_members: Vec<String>,
}

pub struct ContactListService {
    file: ItemsFile,
}

fn clean_name(name: &str) -> Result<String> {
    let name = clean_contact_text(name, usize::MAX, false);
    if name.is_empty() || utf16_len(&name) > LIST_NAME_MAX {
        return Err(ServiceError::invalid(format!(
            "name must be 1-{LIST_NAME_MAX} characters."
        )));
    }
    Ok(name)
}

fn clean_description(text: Option<String>) -> Result<Option<String>> {
    let Some(text) = text.map(|t| clean_contact_text(&t, usize::MAX, true)) else {
        return Ok(None);
    };
    if utf16_len(&text) > LIST_DESCRIPTION_MAX {
        return Err(ServiceError::invalid(format!(
            "description must be at most {LIST_DESCRIPTION_MAX} characters."
        )));
    }
    Ok(Some(text).filter(|t| !t.is_empty()))
}

/// A member as given: addresses lowercased and checked, names cleaned.
fn clean_member(member: ListMember) -> Result<ListMember> {
    Ok(match member {
        ListMember::Contact { contact_id } => {
            let contact_id = contact_id.trim().to_owned();
            if contact_id.is_empty() {
                return Err(ServiceError::invalid("A contact id must not be empty."));
            }
            ListMember::Contact { contact_id }
        }
        ListMember::Address { address, name } => ListMember::Address {
            address: normalize_contact_address(&address).ok_or_else(|| {
                ServiceError::invalid(format!("{address} is not an e-mail address."))
            })?,
            name: name
                .map(|n| clean_contact_text(&n, CONTACT_NAME_MAX, false))
                .filter(|n| !n.is_empty()),
        },
    })
}

fn add_members(list: &mut ContactList, members: Vec<ListMember>) -> Result<()> {
    for member in members {
        let member = clean_member(member)?;
        if !list.members.iter().any(|m| m.key() == member.key()) {
            list.members.push(member);
        }
    }
    if list.members.len() > MAX_MEMBERS {
        return Err(ServiceError::invalid(format!(
            "A list holds at most {MAX_MEMBERS} members."
        )));
    }
    Ok(())
}

/// The list `wanted` names: its id, or its name (case and diacritics ignored).
fn find(items: &Items, wanted: &str) -> Option<ContactList> {
    let wanted = wanted.trim();
    if let Some(list) = items.record::<ContactList>(wanted) {
        return Some(list);
    }
    let folded = fold_text(wanted);
    items
        .records::<ContactList>()
        .into_iter()
        .find(|list| fold_text(&list.name) == folded)
}

fn not_found(wanted: &str) -> ServiceError {
    ServiceError::invalid(format!("No contact list named or with id {wanted}."))
}

fn assert_name_free(items: &Items, name: &str, own_id: Option<&str>) -> Result<()> {
    let folded = fold_text(name);
    if items
        .records::<ContactList>()
        .iter()
        .any(|list| Some(list.id.as_str()) != own_id && fold_text(&list.name) == folded)
    {
        return Err(ServiceError::invalid(format!(
            "A contact list named {name} already exists."
        )));
    }
    Ok(())
}

impl ContactListService {
    pub fn new(config: &ProtonMailConfig) -> Self {
        Self {
            file: ItemsFile::new(
                &config.data_dir,
                "contact-lists.json",
                &config.smtp.username,
                SOURCE,
            ),
        }
    }

    pub fn list(&self) -> Result<Vec<ContactList>> {
        Ok(self.file.load()?.records())
    }

    /// The list with this id or name.
    pub fn get(&self, wanted: &str) -> Result<ContactList> {
        find(&self.file.load()?, wanted).ok_or_else(|| not_found(wanted))
    }

    pub fn create(
        &self,
        name: &str,
        description: Option<String>,
        members: Vec<ListMember>,
    ) -> Result<ContactList> {
        let name = clean_name(name)?;
        let description = clean_description(description)?;
        self.file.locked(|items| {
            if items.records::<ContactList>().len() >= MAX_LISTS {
                return Err(ServiceError::invalid(format!(
                    "There are already {MAX_LISTS} contact lists."
                )));
            }
            assert_name_free(items, &name, None)?;
            let now = now_iso();
            let mut list = ContactList {
                id: uuid::Uuid::new_v4().to_string(),
                name,
                description,
                members: Vec::new(),
                created_at: now.clone(),
                updated_at: now,
            };
            add_members(&mut list, members)?;
            items.insert(&list.id, &list)?;
            self.file.save(items)?;
            Ok(list)
        })
    }

    pub fn update(&self, wanted: &str, update: ListUpdate) -> Result<ContactList> {
        let name = update.name.as_deref().map(clean_name).transpose()?;
        let description = update.description.map(clean_description).transpose()?;
        self.file.locked(|items| {
            let mut list = find(items, wanted).ok_or_else(|| not_found(wanted))?;
            if let Some(name) = name {
                assert_name_free(items, &name, Some(&list.id))?;
                list.name = name;
            }
            if let Some(description) = description {
                list.description = description;
            }
            for key in &update.remove_members {
                let key = key.trim();
                let wanted = normalize_contact_address(key).unwrap_or_else(|| key.to_owned());
                let before = list.members.len();
                list.members.retain(|m| m.key() != wanted);
                if list.members.len() == before {
                    return Err(ServiceError::invalid(format!(
                        "{key} is not a member of {}.",
                        list.name
                    )));
                }
            }
            add_members(&mut list, update.add_members)?;
            list.updated_at = now_iso();
            items.insert(&list.id, &list)?;
            self.file.save(items)?;
            Ok(list)
        })
    }

    pub fn delete(&self, wanted: &str) -> Result<ContactList> {
        self.file.locked(|items| {
            let list = find(items, wanted).ok_or_else(|| not_found(wanted))?;
            items.remove(&list.id);
            self.file.save(items)?;
            Ok(list)
        })
    }
}
