use std::{collections::HashMap, num::NonZeroU32, sync::Arc};

use super::stripes::Stripes;
use crate::rate::Meter;

/// Somebody with at least one connection to this node.
pub struct User {
    pub name: Arc<str>,
    /// The commands of all connections.
    pub commands: Meter,
}

/// The users with connections to this node, and the numbers of these. Anonymous connections have
/// no user.
#[derive(Default)]
pub struct Users(Stripes<HashMap<Arc<str>, Entry>>);

struct Entry {
    user: Arc<User>,
    connections: u32,
}

impl Users {
    /// Adds a connection of the user, unless there are already as many as `limit` allows.
    pub fn enter(&self, name: &str, limit: Option<NonZeroU32>) -> Option<Arc<User>> {
        let mut stripe = self.0.of(name);
        if let Some(entry) = stripe.get_mut(name) {
            if limit.is_some_and(|limit| entry.connections >= limit.get()) {
                return None;
            }
            entry.connections += 1;
            return Some(Arc::clone(&entry.user));
        }
        let user = Arc::new(User {
            name: name.into(),
            commands: Meter::default(),
        });
        let entry = Entry {
            user: Arc::clone(&user),
            connections: 1,
        };
        stripe.insert(Arc::clone(&user.name), entry);
        Some(user)
    }

    /// Ends what [`Self::enter`] started.
    pub fn leave(&self, user: &User) {
        let mut stripe = self.0.of(&user.name);
        let Some(entry) = stripe.get_mut(&user.name) else {
            return;
        };
        entry.connections -= 1;
        if entry.connections == 0 {
            stripe.remove(&user.name);
        }
    }

    pub fn len(&self) -> u32 {
        self.0.sum(HashMap::len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_the_connections_of_one_user() {
        let users = Users::default();
        let limit = NonZeroU32::new(2);
        let first = users.enter("42", limit).unwrap();
        let second = users.enter("42", limit).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(users.enter("42", limit).is_none());
        assert!(users.enter("7", limit).is_some());
        assert_eq!(users.len(), 2);

        users.leave(&first);
        assert!(users.enter("42", limit).is_some());
        users.leave(&first);
        users.leave(&first);
        assert_eq!(users.len(), 1);
    }
}
