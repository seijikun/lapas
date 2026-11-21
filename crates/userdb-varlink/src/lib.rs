//! Serve user and group records to systemd (nss-systemd, userdbctl) via the varlink interface
//! `io.systemd.UserDatabase` on `/run/systemd/userdb/<service>`. See <https://systemd.io/USER_GROUP_API/>
//! and <https://systemd.io/USER_RECORD/>. Like systemd's own services, the socket is open to everyone,
//! and the `privileged` section (password hashes) only goes to root.

use std::{
	path::Path,
	sync::{Arc, RwLock},
};

use futures_util::{Stream, stream};
use serde::Serialize;
use zlink::{Reply, connection::socket::FetchPeerCredentials, interface, introspect};

// ###############################################################
// # CONSTANTS

/// Folder systemd looks for userdb services in.
pub const USERDB_DIR: &str = "/run/systemd/userdb";

// ###############################################################

/// A user served to systemd.
#[derive(Debug, Clone)]
pub struct User {
	pub name: String,
	pub uid: u32,
	pub gid: u32,
	pub real_name: Option<String>,
	pub home: String,
	pub shell: String,
	/// crypt(3) hashes
	pub hashed_passwords: Vec<String>,
	/// The account exists, but may not log in.
	pub locked: bool,
}

/// A group served to systemd.
#[derive(Debug, Clone)]
pub struct Group {
	pub name: String,
	pub gid: u32,
	pub members: Vec<String>,
}

/// The records served; replace them at any time.
#[derive(Debug, Clone, Default)]
pub struct Records {
	pub users: Vec<User>,
	pub groups: Vec<Group>,
}

/// Bind the socket of userdb service `service` (e.g. `io.example.Users`). Once this returns, clients can
/// connect; the returned future serves `records` to them until an error occurs.
pub fn serve(service: &str, records: Arc<RwLock<Records>>) -> zlink::Result<impl Future<Output = zlink::Result<()>> + use<>> {
	let _ = std::fs::create_dir_all(USERDB_DIR);
	serve_at(&Path::new(USERDB_DIR).join(service), service, records)
}

/// Like [`serve`], on the socket `path` (replacing a stale one).
fn serve_at(path: &Path, service: &str, records: Arc<RwLock<Records>>) -> zlink::Result<impl Future<Output = zlink::Result<()>> + use<>> {
	let _ = std::fs::remove_file(path);
	let listener = zlink::tokio::unix::bind(path)?;
	std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o666))?;
	let service = UserDbService {
		userdb: UserDb {
			service: service.to_owned(),
			records,
		},
	};
	Ok(zlink::Server::new(listener, service).run())
}

/// The varlink service: `io.systemd.UserDatabase`, plus the standard `org.varlink.service`.
#[derive(zlink::Service)]
#[zlink(vendor = "LAPAS", product = "userdb", version = "1")]
struct UserDbService {
	userdb: UserDb,
}

/// The `io.systemd.UserDatabase` interface.
struct UserDb {
	/// Name of this userdb service; lookups for other services are refused.
	service: String,
	records: Arc<RwLock<Records>>,
}

/// Errors of `io.systemd.UserDatabase`.
#[derive(Debug, Clone, PartialEq, zlink::ReplyError, introspect::ReplyError)]
#[zlink(interface = "io.systemd.UserDatabase")]
enum UserDbError {
	/// No record matches the lookup.
	NoRecordFound,
	/// The lookup was meant for another userdb service.
	BadService,
	/// Several records match, but the caller asked for only one (no `more` flag).
	ConflictingRecordFound,
}

/// A user record (<https://systemd.io/USER_RECORD/>), as far as we fill it.
#[derive(Debug, Serialize, introspect::Type)]
#[serde(rename_all = "camelCase")]
#[zlink(rename_all = "camelCase")]
struct UserRecord {
	user_name: String,
	uid: u32,
	gid: u32,
	#[serde(skip_serializing_if = "Option::is_none")]
	real_name: Option<String>,
	home_directory: String,
	shell: String,
	disposition: String,
	/// Left out unless set: missing means not locked.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	locked: bool,
	service: String,
	/// Only for root.
	#[serde(skip_serializing_if = "Option::is_none")]
	privileged: Option<Privileged>,
}

/// The `privileged` section of a user record.
#[derive(Debug, Serialize, introspect::Type)]
#[serde(rename_all = "camelCase")]
#[zlink(rename_all = "camelCase")]
struct Privileged {
	hashed_password: Vec<String>,
}

/// Reply of `GetUserRecord`.
#[derive(Debug, Serialize, introspect::Type)]
struct UserReply {
	record: UserRecord,
	/// Set when the privileged section was left out.
	incomplete: bool,
}

/// A group record.
#[derive(Debug, Serialize, introspect::Type)]
#[serde(rename_all = "camelCase")]
#[zlink(rename_all = "camelCase")]
struct GroupRecord {
	group_name: String,
	gid: u32,
	members: Vec<String>,
	disposition: String,
	service: String,
}

/// Reply of `GetGroupRecord`.
#[derive(Debug, Serialize, introspect::Type)]
struct GroupReply {
	record: GroupRecord,
	incomplete: bool,
}

/// Reply of `GetMemberships`: one user/group pair.
#[derive(Debug, Serialize, introspect::Type)]
#[serde(rename_all = "camelCase")]
#[zlink(rename_all = "camelCase")]
struct Membership {
	user_name: String,
	group_name: String,
}

#[interface("io.systemd.UserDatabase")]
impl<Sock> UserDb
where
	Sock::ReadHalf: FetchPeerCredentials,
{
	#[zlink(more)]
	async fn get_user_record(
		&self, more: bool, uid: Option<u32>, #[zlink(rename = "userName")] user_name: Option<String>, service: String,
		#[zlink(connection)] conn: &mut Connection<Sock>,
	) -> impl Stream<Item = Result<Reply<UserReply>, UserDbError>> + Unpin {
		let root = conn.peer_credentials().await.is_ok_and(|c| c.unix_user_id().is_root());
		let records = self.records.read().unwrap();
		let users = records
			.users
			.iter()
			.filter(|u| uid.is_none_or(|uid| uid == u.uid) && user_name.as_ref().is_none_or(|n| *n == u.name));
		let users = users.map(|u| UserReply {
			record: UserRecord {
				user_name: u.name.clone(),
				uid: u.uid,
				gid: u.gid,
				real_name: u.real_name.clone(),
				home_directory: u.home.clone(),
				shell: u.shell.clone(),
				disposition: "regular".into(),
				locked: u.locked,
				service: self.service.clone(),
				privileged: root.then(|| Privileged {
					hashed_password: u.hashed_passwords.clone(),
				}),
			},
			incomplete: !root,
		});
		self.replies(&service, more, users.collect())
	}

	#[zlink(more)]
	async fn get_group_record(
		&self, more: bool, gid: Option<u32>, #[zlink(rename = "groupName")] group_name: Option<String>, service: String,
	) -> impl Stream<Item = Result<Reply<GroupReply>, UserDbError>> + Unpin {
		let records = self.records.read().unwrap();
		let groups = records
			.groups
			.iter()
			.filter(|g| gid.is_none_or(|gid| gid == g.gid) && group_name.as_ref().is_none_or(|n| *n == g.name));
		let groups = groups.map(|g| GroupReply {
			record: GroupRecord {
				group_name: g.name.clone(),
				gid: g.gid,
				members: g.members.clone(),
				disposition: "regular".into(),
				service: self.service.clone(),
			},
			incomplete: false,
		});
		self.replies(&service, more, groups.collect())
	}

	#[zlink(more)]
	async fn get_memberships(
		&self, more: bool, #[zlink(rename = "userName")] user_name: Option<String>,
		#[zlink(rename = "groupName")] group_name: Option<String>, service: String,
	) -> impl Stream<Item = Result<Reply<Membership>, UserDbError>> + Unpin {
		let records = self.records.read().unwrap();
		let pairs = records.groups.iter().flat_map(|g| g.members.iter().map(move |m| (m, &g.name)));
		let pairs = pairs.filter(|(u, g)| user_name.as_ref().is_none_or(|n| n == *u) && group_name.as_ref().is_none_or(|n| n == *g));
		let memberships = pairs.map(|(u, g)| Membership {
			user_name: u.clone(),
			group_name: g.clone(),
		});
		self.replies(&service, more, memberships.collect())
	}
}

impl UserDb {
	/// The replies to a lookup for `service` that found `found`: an error for another service, no
	/// match, or several matches without `more`; otherwise one reply per match.
	fn replies<T>(&self, service: &str, more: bool, found: Vec<T>) -> impl Stream<Item = Result<Reply<T>, UserDbError>> + Unpin + use<T> {
		let error = match found.len() {
			_ if service != self.service => Some(UserDbError::BadService),
			0 => Some(UserDbError::NoRecordFound),
			n if n > 1 && !more => Some(UserDbError::ConflictingRecordFound),
			_ => None,
		};
		let replies = match error {
			Some(error) => vec![Err(error)],
			None => {
				let last = found.len() - 1;
				found
					.into_iter()
					.enumerate()
					.map(|(i, item)| Ok(Reply::new(Some(item)).set_continues(Some(i < last))))
					.collect()
			},
		};
		stream::iter(replies)
	}
}

#[cfg(test)]
mod tests {
	use serde_json::{Value, json};
	use tokio::{
		io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
		net::UnixStream,
	};

	use super::*;

	/// Records with two users sharing a name prefix and a group containing both.
	fn records() -> Arc<RwLock<Records>> {
		let user = |name: &str, uid| User {
			name: name.into(),
			uid,
			gid: 1000,
			real_name: (name == "alice").then(|| "Alice".into()),
			home: format!("/home/{name}"),
			shell: "/bin/bash".into(),
			hashed_passwords: vec![format!("$6$hash-of-{name}")],
			locked: name == "bob",
		};
		Arc::new(RwLock::new(Records {
			users: vec![user("alice", 1001), user("bob", 1002)],
			groups: vec![Group {
				name: "players".into(),
				gid: 1000,
				members: vec!["alice".into(), "bob".into()],
			}],
		}))
	}

	/// Send one varlink call and collect its replies (all of them, if `more` is set).
	async fn call(conn: &mut BufReader<UnixStream>, method: &str, parameters: Value, more: bool) -> Vec<Value> {
		let mut call = json!({ "method": format!("io.systemd.UserDatabase.{method}"), "parameters": parameters });
		if more {
			call["more"] = json!(true);
		}
		let mut bytes = serde_json::to_vec(&call).unwrap();
		bytes.push(0);
		conn.get_mut().write_all(&bytes).await.unwrap();
		let mut replies = Vec::new();
		loop {
			let mut buf = Vec::new();
			conn.read_until(0, &mut buf).await.unwrap();
			buf.pop();
			let reply: Value = serde_json::from_slice(&buf).unwrap();
			let continues = reply["continues"] == json!(true);
			replies.push(reply);
			if !continues {
				return replies;
			}
		}
	}

	#[tokio::test]
	async fn serves_userdb_calls() {
		let dir = std::env::temp_dir().join(format!("userdb-varlink-test-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		std::fs::create_dir(&dir).unwrap();
		let path = dir.join("io.test.Users");
		// the server runs until the client checks are done
		tokio::select! {
			result = serve_at(&path, "io.test.Users", records()).unwrap() => panic!("server stopped: {result:?}"),
			() = client_checks(&path) => {},
		}
		std::fs::remove_dir_all(&dir).unwrap();
	}

	/// Talk to the server at `path` and check its replies.
	async fn client_checks(path: &Path) {
		while !path.exists() {
			tokio::task::yield_now().await;
		}
		let mut conn = BufReader::new(UnixStream::connect(path).await.unwrap());
		let svc = "io.test.Users";
		let root = rustix::process::geteuid().is_root();

		let reply = call(&mut conn, "GetUserRecord", json!({ "userName": "alice", "service": svc }), false).await;
		let reply = &reply[0]["parameters"];
		let record = &reply["record"];
		assert_eq!(record["userName"], "alice");
		assert_eq!((record["uid"].clone(), record["realName"].clone()), (json!(1001), json!("Alice")));
		assert_eq!(record["homeDirectory"], "/home/alice");
		assert!(record.get("locked").is_none());
		assert_eq!(record.get("privileged").is_some(), root);
		assert_eq!(reply["incomplete"], json!(!root));
		if root {
			assert_eq!(record["privileged"]["hashedPassword"], json!(["$6$hash-of-alice"]));
		}

		// parameters of newer systemd versions are ignored
		let parameters = json!({ "uid": 1002, "service": svc, "fuzzyNames": ["b"], "dispositionMask": ["regular"] });
		let reply = call(&mut conn, "GetUserRecord", parameters, false).await;
		assert_eq!(reply[0]["parameters"]["record"]["userName"], "bob");
		assert!(reply[0]["parameters"]["record"].get("realName").is_none());
		assert_eq!(reply[0]["parameters"]["record"]["locked"], json!(true));

		// all users: one reply per record with `more`, an error without
		let all = call(&mut conn, "GetUserRecord", json!({ "service": svc }), true).await;
		assert_eq!(all.len(), 2);
		assert_eq!(all[0]["continues"], json!(true));
		assert!(all[1].get("continues").is_none_or(|c| c == &json!(false)));
		let reply = call(&mut conn, "GetUserRecord", json!({ "service": svc }), false).await;
		assert_eq!(reply[0]["error"], "io.systemd.UserDatabase.ConflictingRecordFound");

		let reply = call(&mut conn, "GetUserRecord", json!({ "userName": "carol", "service": svc }), false).await;
		assert_eq!(reply[0]["error"], "io.systemd.UserDatabase.NoRecordFound");
		let reply = call(
			&mut conn,
			"GetUserRecord",
			json!({ "userName": "alice", "service": "io.other" }),
			false,
		)
		.await;
		assert_eq!(reply[0]["error"], "io.systemd.UserDatabase.BadService");

		let reply = call(&mut conn, "GetGroupRecord", json!({ "gid": 1000, "service": svc }), false).await;
		let record = &reply[0]["parameters"]["record"];
		assert_eq!(
			(record["groupName"].clone(), record["members"].clone()),
			(json!("players"), json!(["alice", "bob"]))
		);
		assert_eq!(reply[0]["parameters"]["incomplete"], json!(false));

		let memberships = call(&mut conn, "GetMemberships", json!({ "groupName": "players", "service": svc }), true).await;
		let pairs: Vec<_> = memberships.iter().map(|r| r["parameters"].clone()).collect();
		assert_eq!(pairs, vec![
			json!({ "userName": "alice", "groupName": "players" }),
			json!({ "userName": "bob", "groupName": "players" })
		]);
	}
}
