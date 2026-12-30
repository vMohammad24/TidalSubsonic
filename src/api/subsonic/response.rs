use std::borrow::Cow;
use std::fmt::Display;

use actix_web::body::BoxBody;
use actix_web::http::header::ContentType;
use actix_web::{HttpMessage, HttpRequest, HttpResponse, Responder};
use serde::Serialize;
use serde::ser::{
	SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant, SerializeTuple,
	SerializeTupleStruct, SerializeTupleVariant, Serializer,
};

use crate::api::error::AppError;
use crate::api::subsonic::middleware::SubsonicContext;
use crate::api::subsonic::models::{SubsonicResponse, SubsonicResponseWrapper};
use crate::util::http_client::with_merged_query_string;

const DEFAULT_JSONP_CALLBACK: &str = "subsonicCallback";
const MAX_JSONP_CALLBACK_LEN: usize = 128;
const XML_DECLARATION: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n";

pub struct SubsonicResponder(pub SubsonicResponseWrapper);

pub struct ApiResult(pub Result<SubsonicResponseWrapper, AppError>);

impl ApiResult {
	pub fn from_result<E: Into<AppError>>(res: Result<SubsonicResponseWrapper, E>) -> Self {
		ApiResult(res.map_err(Into::into))
	}
}

impl<E: Into<AppError>> From<Result<SubsonicResponseWrapper, E>> for ApiResult {
	fn from(res: Result<SubsonicResponseWrapper, E>) -> Self {
		ApiResult(res.map_err(Into::into))
	}
}

impl Responder for ApiResult {
	type Body = BoxBody;

	fn respond_to(self, req: &HttpRequest) -> HttpResponse<Self::Body> {
		match self.0 {
			Ok(wrapper) => SubsonicResponder(wrapper).respond_to(req),
			Err(err) => {
				let (code, msg) = err.into_subsonic_code_and_msg();
				let error_wrapper = SubsonicResponseWrapper::error(code, msg);
				SubsonicResponder(error_wrapper).respond_to(req)
			}
		}
	}
}

fn decode_query_component(raw: &str) -> Cow<'_, str> {
	if !raw.contains(['+', '%']) {
		return Cow::Borrowed(raw);
	}
	if !raw.contains('+') {
		return match urlencoding::decode(raw) {
			Ok(decoded) => decoded,
			Err(_) => Cow::Borrowed(raw),
		};
	}
	let replaced = raw.replace('+', " ");
	match urlencoding::decode(&replaced) {
		Ok(Cow::Borrowed(_)) => Cow::Owned(replaced),
		Ok(Cow::Owned(decoded)) => Cow::Owned(decoded),
		Err(_) => Cow::Owned(replaced),
	}
}

fn extract_last_format(query: &str) -> &'static str {
	let mut last: Option<Cow<'_, str>> = None;
	for pair in query.split('&') {
		if pair.is_empty() {
			continue;
		}
		let (raw_key, raw_val) = pair.split_once('=').unwrap_or((pair, ""));
		if decode_query_component(raw_key) == "f" {
			last = Some(decode_query_component(raw_val));
		}
	}
	normalize_format(last.as_deref())
}

fn extract_jsonp_callback(query: &str) -> Result<Cow<'_, str>, ()> {
	let mut last: Option<Cow<'_, str>> = None;
	for pair in query.split('&') {
		if pair.is_empty() {
			continue;
		}
		let (raw_key, raw_val) = pair.split_once('=').unwrap_or((pair, ""));
		if decode_query_component(raw_key) == "callback" {
			let decoded = decode_query_component(raw_val);
			if !is_valid_jsonp_callback(&decoded) {
				return Err(());
			}
			last = Some(decoded);
		}
	}
	Ok(last.unwrap_or(Cow::Borrowed(DEFAULT_JSONP_CALLBACK)))
}

fn normalize_format(raw: Option<&str>) -> &'static str {
	match raw {
		Some(fmt) if fmt.eq_ignore_ascii_case("json") => "json",
		Some(fmt) if fmt.eq_ignore_ascii_case("jsonp") => "jsonp",
		_ => "xml",
	}
}

pub(super) fn is_valid_jsonp_callback(cb: &str) -> bool {
	if cb.is_empty() || cb.len() > MAX_JSONP_CALLBACK_LEN {
		return false;
	}
	cb.split('.').all(|segment| {
		let mut chars = segment.chars();
		let Some(first) = chars.next() else {
			return false;
		};
		(first.is_ascii_alphabetic() || first == '_' || first == '$')
			&& chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
	})
}

#[inline]
fn transform_static_key(key: &'static str) -> &'static str {
	if key == "$text" {
		"value"
	} else if let Some(stripped) = key.strip_prefix('@') {
		stripped
	} else {
		key
	}
}

#[inline]
fn transform_key(key: &str) -> &str {
	if key == "$text" {
		"value"
	} else if let Some(stripped) = key.strip_prefix('@') {
		stripped
	} else {
		key
	}
}

#[repr(transparent)]
struct JsonKeyTransformSerialize<'a, T: ?Sized>(&'a T);

impl<T: Serialize + ?Sized> Serialize for JsonKeyTransformSerialize<'_, T> {
	#[inline]
	fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		self.0.serialize(JsonKeyTransformSerializer(serializer))
	}
}

#[repr(transparent)]
struct JsonKeyTransformKey<'a, T: ?Sized>(&'a T);

impl<T: Serialize + ?Sized> Serialize for JsonKeyTransformKey<'_, T> {
	#[inline]
	fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		self.0.serialize(JsonKeyTransformKeySerializer(serializer))
	}
}

struct JsonKeyTransformSerializer<S>(S);

struct JsonKeyTransformCompound<C>(C);

impl<S: Serializer> Serializer for JsonKeyTransformSerializer<S> {
	type Ok = S::Ok;
	type Error = S::Error;

	type SerializeSeq = JsonKeyTransformCompound<S::SerializeSeq>;
	type SerializeTuple = JsonKeyTransformCompound<S::SerializeTuple>;
	type SerializeTupleStruct = JsonKeyTransformCompound<S::SerializeTupleStruct>;
	type SerializeTupleVariant = JsonKeyTransformCompound<S::SerializeTupleVariant>;
	type SerializeMap = JsonKeyTransformCompound<S::SerializeMap>;
	type SerializeStruct = JsonKeyTransformCompound<S::SerializeStruct>;
	type SerializeStructVariant = JsonKeyTransformCompound<S::SerializeStructVariant>;

	#[inline]
	fn serialize_bool(self, v: bool) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_bool(v)
	}

	#[inline]
	fn serialize_i8(self, v: i8) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_i8(v)
	}

	#[inline]
	fn serialize_i16(self, v: i16) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_i16(v)
	}

	#[inline]
	fn serialize_i32(self, v: i32) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_i32(v)
	}

	#[inline]
	fn serialize_i64(self, v: i64) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_i64(v)
	}

	#[inline]
	fn serialize_i128(self, v: i128) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_i128(v)
	}

	#[inline]
	fn serialize_u8(self, v: u8) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_u8(v)
	}

	#[inline]
	fn serialize_u16(self, v: u16) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_u16(v)
	}

	#[inline]
	fn serialize_u32(self, v: u32) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_u32(v)
	}

	#[inline]
	fn serialize_u64(self, v: u64) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_u64(v)
	}

	#[inline]
	fn serialize_u128(self, v: u128) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_u128(v)
	}

	#[inline]
	fn serialize_f32(self, v: f32) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_f32(v)
	}

	#[inline]
	fn serialize_f64(self, v: f64) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_f64(v)
	}

	#[inline]
	fn serialize_char(self, v: char) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_char(v)
	}

	#[inline]
	fn serialize_str(self, v: &str) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_str(v)
	}

	#[inline]
	fn serialize_bytes(self, v: &[u8]) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_bytes(v)
	}

	#[inline]
	fn serialize_none(self) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_none()
	}

	#[inline]
	fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_some(&JsonKeyTransformSerialize(value))
	}

	#[inline]
	fn serialize_unit(self) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_unit()
	}

	#[inline]
	fn serialize_unit_struct(self, name: &'static str) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_unit_struct(name)
	}

	#[inline]
	fn serialize_unit_variant(
		self,
		name: &'static str,
		variant_index: u32,
		variant: &'static str,
	) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_unit_variant(name, variant_index, variant)
	}

	#[inline]
	fn serialize_newtype_struct<T: ?Sized + Serialize>(
		self,
		name: &'static str,
		value: &T,
	) -> Result<Self::Ok, Self::Error> {
		self.0
			.serialize_newtype_struct(name, &JsonKeyTransformSerialize(value))
	}

	#[inline]
	fn serialize_newtype_variant<T: ?Sized + Serialize>(
		self,
		name: &'static str,
		variant_index: u32,
		variant: &'static str,
		value: &T,
	) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_newtype_variant(
			name,
			variant_index,
			variant,
			&JsonKeyTransformSerialize(value),
		)
	}

	#[inline]
	fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
		self.0.serialize_seq(len).map(JsonKeyTransformCompound)
	}

	#[inline]
	fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, Self::Error> {
		self.0.serialize_tuple(len).map(JsonKeyTransformCompound)
	}

	#[inline]
	fn serialize_tuple_struct(
		self,
		name: &'static str,
		len: usize,
	) -> Result<Self::SerializeTupleStruct, Self::Error> {
		self.0
			.serialize_tuple_struct(name, len)
			.map(JsonKeyTransformCompound)
	}

	#[inline]
	fn serialize_tuple_variant(
		self,
		name: &'static str,
		variant_index: u32,
		variant: &'static str,
		len: usize,
	) -> Result<Self::SerializeTupleVariant, Self::Error> {
		self.0
			.serialize_tuple_variant(name, variant_index, variant, len)
			.map(JsonKeyTransformCompound)
	}

	#[inline]
	fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
		self.0.serialize_map(len).map(JsonKeyTransformCompound)
	}

	#[inline]
	fn serialize_struct(
		self,
		name: &'static str,
		len: usize,
	) -> Result<Self::SerializeStruct, Self::Error> {
		self.0
			.serialize_struct(name, len)
			.map(JsonKeyTransformCompound)
	}

	#[inline]
	fn serialize_struct_variant(
		self,
		name: &'static str,
		variant_index: u32,
		variant: &'static str,
		len: usize,
	) -> Result<Self::SerializeStructVariant, Self::Error> {
		self.0
			.serialize_struct_variant(name, variant_index, variant, len)
			.map(JsonKeyTransformCompound)
	}

	#[inline]
	fn collect_str<T: ?Sized + Display>(self, value: &T) -> Result<Self::Ok, Self::Error> {
		self.0.collect_str(value)
	}

	#[inline]
	fn is_human_readable(&self) -> bool {
		self.0.is_human_readable()
	}
}

impl<C: SerializeSeq> SerializeSeq for JsonKeyTransformCompound<C> {
	type Ok = C::Ok;
	type Error = C::Error;

	#[inline]
	fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
		self.0.serialize_element(&JsonKeyTransformSerialize(value))
	}

	#[inline]
	fn end(self) -> Result<Self::Ok, Self::Error> {
		self.0.end()
	}
}

impl<C: SerializeTuple> SerializeTuple for JsonKeyTransformCompound<C> {
	type Ok = C::Ok;
	type Error = C::Error;

	#[inline]
	fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
		self.0.serialize_element(&JsonKeyTransformSerialize(value))
	}

	#[inline]
	fn end(self) -> Result<Self::Ok, Self::Error> {
		self.0.end()
	}
}

impl<C: SerializeTupleStruct> SerializeTupleStruct for JsonKeyTransformCompound<C> {
	type Ok = C::Ok;
	type Error = C::Error;

	#[inline]
	fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
		self.0.serialize_field(&JsonKeyTransformSerialize(value))
	}

	#[inline]
	fn end(self) -> Result<Self::Ok, Self::Error> {
		self.0.end()
	}
}

impl<C: SerializeTupleVariant> SerializeTupleVariant for JsonKeyTransformCompound<C> {
	type Ok = C::Ok;
	type Error = C::Error;

	#[inline]
	fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
		self.0.serialize_field(&JsonKeyTransformSerialize(value))
	}

	#[inline]
	fn end(self) -> Result<Self::Ok, Self::Error> {
		self.0.end()
	}
}

impl<C: SerializeMap> SerializeMap for JsonKeyTransformCompound<C> {
	type Ok = C::Ok;
	type Error = C::Error;

	#[inline]
	fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), Self::Error> {
		self.0.serialize_key(&JsonKeyTransformKey(key))
	}

	#[inline]
	fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
		self.0.serialize_value(&JsonKeyTransformSerialize(value))
	}

	#[inline]
	fn serialize_entry<K: ?Sized + Serialize, V: ?Sized + Serialize>(
		&mut self,
		key: &K,
		value: &V,
	) -> Result<(), Self::Error> {
		self.0
			.serialize_entry(&JsonKeyTransformKey(key), &JsonKeyTransformSerialize(value))
	}

	#[inline]
	fn end(self) -> Result<Self::Ok, Self::Error> {
		self.0.end()
	}
}

impl<C: SerializeStruct> SerializeStruct for JsonKeyTransformCompound<C> {
	type Ok = C::Ok;
	type Error = C::Error;

	#[inline]
	fn serialize_field<T: ?Sized + Serialize>(
		&mut self,
		key: &'static str,
		value: &T,
	) -> Result<(), Self::Error> {
		self.0
			.serialize_field(transform_static_key(key), &JsonKeyTransformSerialize(value))
	}

	#[inline]
	fn skip_field(&mut self, key: &'static str) -> Result<(), Self::Error> {
		self.0.skip_field(transform_static_key(key))
	}

	#[inline]
	fn end(self) -> Result<Self::Ok, Self::Error> {
		self.0.end()
	}
}

impl<C: SerializeStructVariant> SerializeStructVariant for JsonKeyTransformCompound<C> {
	type Ok = C::Ok;
	type Error = C::Error;

	#[inline]
	fn serialize_field<T: ?Sized + Serialize>(
		&mut self,
		key: &'static str,
		value: &T,
	) -> Result<(), Self::Error> {
		self.0
			.serialize_field(transform_static_key(key), &JsonKeyTransformSerialize(value))
	}

	#[inline]
	fn skip_field(&mut self, key: &'static str) -> Result<(), Self::Error> {
		self.0.skip_field(transform_static_key(key))
	}

	#[inline]
	fn end(self) -> Result<Self::Ok, Self::Error> {
		self.0.end()
	}
}

struct JsonKeyTransformKeySerializer<S>(S);

impl<S: Serializer> Serializer for JsonKeyTransformKeySerializer<S> {
	type Ok = S::Ok;
	type Error = S::Error;

	type SerializeSeq = S::SerializeSeq;
	type SerializeTuple = S::SerializeTuple;
	type SerializeTupleStruct = S::SerializeTupleStruct;
	type SerializeTupleVariant = S::SerializeTupleVariant;
	type SerializeMap = S::SerializeMap;
	type SerializeStruct = S::SerializeStruct;
	type SerializeStructVariant = S::SerializeStructVariant;

	#[inline]
	fn serialize_bool(self, v: bool) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_bool(v)
	}

	#[inline]
	fn serialize_i8(self, v: i8) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_i8(v)
	}

	#[inline]
	fn serialize_i16(self, v: i16) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_i16(v)
	}

	#[inline]
	fn serialize_i32(self, v: i32) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_i32(v)
	}

	#[inline]
	fn serialize_i64(self, v: i64) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_i64(v)
	}

	#[inline]
	fn serialize_i128(self, v: i128) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_i128(v)
	}

	#[inline]
	fn serialize_u8(self, v: u8) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_u8(v)
	}

	#[inline]
	fn serialize_u16(self, v: u16) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_u16(v)
	}

	#[inline]
	fn serialize_u32(self, v: u32) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_u32(v)
	}

	#[inline]
	fn serialize_u64(self, v: u64) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_u64(v)
	}

	#[inline]
	fn serialize_u128(self, v: u128) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_u128(v)
	}

	#[inline]
	fn serialize_f32(self, v: f32) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_f32(v)
	}

	#[inline]
	fn serialize_f64(self, v: f64) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_f64(v)
	}

	#[inline]
	fn serialize_char(self, v: char) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_char(v)
	}

	#[inline]
	fn serialize_str(self, v: &str) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_str(transform_key(v))
	}

	#[inline]
	fn serialize_bytes(self, v: &[u8]) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_bytes(v)
	}

	#[inline]
	fn serialize_none(self) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_none()
	}

	#[inline]
	fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_some(&JsonKeyTransformKey(value))
	}

	#[inline]
	fn serialize_unit(self) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_unit()
	}

	#[inline]
	fn serialize_unit_struct(self, name: &'static str) -> Result<Self::Ok, Self::Error> {
		self.0.serialize_unit_struct(name)
	}

	#[inline]
	fn serialize_unit_variant(
		self,
		name: &'static str,
		variant_index: u32,
		variant: &'static str,
	) -> Result<Self::Ok, Self::Error> {
		self.0
			.serialize_unit_variant(name, variant_index, transform_static_key(variant))
	}

	#[inline]
	fn serialize_newtype_struct<T: ?Sized + Serialize>(
		self,
		name: &'static str,
		value: &T,
	) -> Result<Self::Ok, Self::Error> {
		self.0
			.serialize_newtype_struct(name, &JsonKeyTransformKey(value))
	}

	#[inline]
	fn serialize_newtype_variant<T: ?Sized + Serialize>(
		self,
		name: &'static str,
		variant_index: u32,
		variant: &'static str,
		value: &T,
	) -> Result<Self::Ok, Self::Error> {
		self.0
			.serialize_newtype_variant(name, variant_index, variant, value)
	}

	#[inline]
	fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
		self.0.serialize_seq(len)
	}

	#[inline]
	fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, Self::Error> {
		self.0.serialize_tuple(len)
	}

	#[inline]
	fn serialize_tuple_struct(
		self,
		name: &'static str,
		len: usize,
	) -> Result<Self::SerializeTupleStruct, Self::Error> {
		self.0.serialize_tuple_struct(name, len)
	}

	#[inline]
	fn serialize_tuple_variant(
		self,
		name: &'static str,
		variant_index: u32,
		variant: &'static str,
		len: usize,
	) -> Result<Self::SerializeTupleVariant, Self::Error> {
		self.0
			.serialize_tuple_variant(name, variant_index, variant, len)
	}

	#[inline]
	fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
		self.0.serialize_map(len)
	}

	#[inline]
	fn serialize_struct(
		self,
		name: &'static str,
		len: usize,
	) -> Result<Self::SerializeStruct, Self::Error> {
		self.0.serialize_struct(name, len)
	}

	#[inline]
	fn serialize_struct_variant(
		self,
		name: &'static str,
		variant_index: u32,
		variant: &'static str,
		len: usize,
	) -> Result<Self::SerializeStructVariant, Self::Error> {
		self.0
			.serialize_struct_variant(name, variant_index, variant, len)
	}

	#[inline]
	fn collect_str<T: ?Sized + Display>(self, value: &T) -> Result<Self::Ok, Self::Error> {
		let s = value.to_string();
		self.0.serialize_str(transform_key(&s))
	}

	#[inline]
	fn is_human_readable(&self) -> bool {
		self.0.is_human_readable()
	}
}

pub(super) fn serialize_subsonic_json_into<T: Serialize + ?Sized>(
	value: &T,
	out: &mut Vec<u8>,
) -> serde_json::Result<()> {
	let mut ser = serde_json::Serializer::new(out);
	value.serialize(JsonKeyTransformSerializer(&mut ser))
}

fn estimate_response_capacity(resp: &SubsonicResponse) -> usize {
	const SONG: usize = 2304;
	const ALBUM: usize = 1024;
	let mut cap = 256usize;
	if let Some(list) = &resp.album_list {
		cap = cap.saturating_add(list.album.len().saturating_mul(ALBUM));
	}
	if let Some(list) = &resp.album_list2 {
		cap = cap.saturating_add(list.album.len().saturating_mul(ALBUM));
	}
	if let Some(album) = &resp.album {
		cap = cap.saturating_add(ALBUM);
		if let Some(songs) = &album.song {
			cap = cap.saturating_add(songs.len().saturating_mul(SONG));
		}
	}
	if resp.song.is_some() {
		cap = cap.saturating_add(SONG);
	}
	if let Some(artist) = &resp.artist {
		cap = cap.saturating_add(256);
		if let Some(albums) = &artist.album {
			cap = cap.saturating_add(albums.len().saturating_mul(ALBUM));
		}
	}
	if let Some(sr) = &resp.search_result2 {
		cap = cap.saturating_add(sr.song.as_ref().map_or(0, |v| v.len().saturating_mul(SONG)));
		cap = cap.saturating_add(
			sr.album
				.as_ref()
				.map_or(0, |v| v.len().saturating_mul(ALBUM)),
		);
		cap = cap.saturating_add(
			sr.artist
				.as_ref()
				.map_or(0, |v| v.len().saturating_mul(256)),
		);
	}
	if let Some(sr) = &resp.search_result3 {
		cap = cap.saturating_add(sr.song.as_ref().map_or(0, |v| v.len().saturating_mul(SONG)));
		cap = cap.saturating_add(
			sr.album
				.as_ref()
				.map_or(0, |v| v.len().saturating_mul(ALBUM)),
		);
		cap = cap.saturating_add(
			sr.artist
				.as_ref()
				.map_or(0, |v| v.len().saturating_mul(256)),
		);
	}
	if let Some(top) = &resp.top_songs {
		cap = cap.saturating_add(top.song.len().saturating_mul(SONG));
	}
	if let Some(playlists) = &resp.playlists {
		cap = cap.saturating_add(playlists.playlist.len().saturating_mul(320));
	}
	if let Some(playlist) = &resp.playlist {
		cap = cap.saturating_add(320);
		if let Some(entries) = &playlist.entry {
			cap = cap.saturating_add(entries.len().saturating_mul(SONG));
		}
	}
	if let Some(similar) = resp.similar_songs.as_ref().or(resp.similar_songs2.as_ref()) {
		cap = cap.saturating_add(similar.song.len().saturating_mul(SONG));
	}
	if let Some(indexes) = &resp.indexes {
		for idx in &indexes.index {
			cap = cap.saturating_add(32 + idx.artist.len().saturating_mul(256));
		}
	}
	if let Some(artists) = &resp.artists {
		for idx in &artists.index {
			cap = cap.saturating_add(32 + idx.artist.len().saturating_mul(256));
		}
	}
	if let Some(random) = &resp.random_songs {
		cap = cap.saturating_add(random.song.len().saturating_mul(SONG));
	}
	if let Some(by_genre) = &resp.songs_by_genre {
		cap = cap.saturating_add(by_genre.song.len().saturating_mul(SONG));
	}
	if let Some(starred) = &resp.starred {
		cap = cap.saturating_add(starred.song.len().saturating_mul(SONG));
		cap = cap.saturating_add(starred.album.len().saturating_mul(ALBUM));
		cap = cap.saturating_add(starred.artist.len().saturating_mul(256));
	}
	if let Some(starred) = &resp.starred2 {
		cap = cap.saturating_add(starred.song.len().saturating_mul(SONG));
		cap = cap.saturating_add(starred.album.len().saturating_mul(ALBUM));
		cap = cap.saturating_add(starred.artist.len().saturating_mul(256));
	}
	if let Some(genres) = &resp.genres
		&& let Some(list) = &genres.genre
	{
		cap = cap.saturating_add(list.len().saturating_mul(64));
	}
	if let Some(pq) = resp
		.play_queue
		.as_ref()
		.or(resp.play_queue_by_index.as_ref())
		&& let Some(entries) = &pq.entry
	{
		cap = cap.saturating_add(entries.len().saturating_mul(SONG));
	}
	if let Some(bookmarks) = &resp.bookmarks {
		cap = cap.saturating_add(bookmarks.bookmark.len().saturating_mul(640));
	}
	if let Some(dir) = &resp.directory
		&& let Some(children) = &dir.child
	{
		cap = cap.saturating_add(children.len().saturating_mul(448));
	}
	if let Some(lyrics) = &resp.lyrics {
		cap = cap.saturating_add(lyrics.value.as_str().len().saturating_add(128));
	}
	if let Some(lyrics_list) = &resp.lyrics_list {
		for item in &lyrics_list.structured_lyrics {
			cap = cap.saturating_add(128 + item.line.len().saturating_mul(64));
		}
	}
	cap
}

fn serialize_subsonic_xml_into(
	response: &mut SubsonicResponse,
	out: &mut String,
) -> Result<(), quick_xml::se::SeError> {
	let (queue, name) = match (&mut response.play_queue, &mut response.play_queue_by_index) {
		(Some(queue), None) => (queue, "playQueue"),
		(None, Some(queue)) => (queue, "playQueueByIndex"),
		_ => return quick_xml::se::to_writer(out, response).map(drop),
	};
	let Some(entries) = queue.entry.take_if(|v| !v.is_empty()) else {
		return quick_xml::se::to_writer(out, response).map(drop);
	};
	let start = out.len();
	let result = quick_xml::se::to_writer(&mut *out, response);
	let entries = match (&mut response.play_queue, &mut response.play_queue_by_index) {
		(Some(queue), None) | (None, Some(queue)) => &*queue.entry.insert(entries),
		_ => return result.map(drop),
	};
	result?;
	const END: &str = "/></subsonic-response>";
	if let Some(prefix) = out.strip_suffix(END)
		&& let Some((_, element)) = prefix.rsplit_once('<')
		&& element.split_once(' ').is_some_and(|(tag, _)| tag == name)
	{
		out.truncate(prefix.len());
		out.push('>');
		for entry in entries {
			quick_xml::se::to_writer_with_root(&mut *out, "entry", entry)?;
		}
		out.push_str("</");
		out.push_str(name);
		out.push_str("></subsonic-response>");
		return Ok(());
	}
	out.truncate(start);
	quick_xml::se::to_writer(out, response).map(drop)
}

impl Responder for SubsonicResponder {
	type Body = BoxBody;

	fn respond_to(mut self, req: &HttpRequest) -> HttpResponse<Self::Body> {
		let format: &'static str = if let Some(ctx) = req.extensions().get::<SubsonicContext>() {
			normalize_format(Some(ctx.format))
		} else {
			with_merged_query_string(req, extract_last_format)
		};

		let estimated_cap = estimate_response_capacity(&self.0.response);

		if format == "xml" {
			self.0.response.xmlns = Some(Cow::Borrowed("http://subsonic.org/restapi"));
			let mut xml_buf = String::with_capacity(XML_DECLARATION.len() + estimated_cap);
			xml_buf.push_str(XML_DECLARATION);
			return match serialize_subsonic_xml_into(&mut self.0.response, &mut xml_buf) {
				Ok(_) => HttpResponse::Ok()
					.content_type(ContentType::xml())
					.body(xml_buf),
				Err(e) => HttpResponse::InternalServerError()
					.content_type(ContentType::plaintext())
					.body(format!("XML Serialization Error: {}", e)),
			};
		}

		if format == "jsonp" {
			let jsonp_body = with_merged_query_string(req, |query| {
				let Ok(callback) = extract_jsonp_callback(query) else {
					let error =
						SubsonicResponseWrapper::error(0, "Invalid JSONP callback parameter");
					return Err(HttpResponse::BadRequest().json(JsonKeyTransformSerialize(&error)));
				};

				let mut buf = Vec::with_capacity(estimated_cap + callback.len() + 3);
				buf.extend_from_slice(callback.as_bytes());
				buf.push(b'(');
				if let Err(e) = serialize_subsonic_json_into(&self.0, &mut buf) {
					return Err(HttpResponse::InternalServerError()
						.content_type(ContentType::plaintext())
						.body(format!("JSON Serialization Error: {}", e)));
				}
				buf.extend_from_slice(b");");
				Ok(buf)
			});

			match jsonp_body {
				Ok(buf) => HttpResponse::Ok()
					.content_type("application/javascript")
					.insert_header(("X-Content-Type-Options", "nosniff"))
					.body(buf),
				Err(err_resp) => err_resp,
			}
		} else {
			let mut buf = Vec::with_capacity(estimated_cap);
			if let Err(e) = serialize_subsonic_json_into(&self.0, &mut buf) {
				return HttpResponse::InternalServerError()
					.content_type(ContentType::plaintext())
					.body(format!("JSON Serialization Error: {}", e));
			}

			HttpResponse::Ok()
				.content_type(ContentType::json())
				.body(buf)
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::util::http_client::MergedQueryString;
	use actix_web::body::to_bytes;
	use actix_web::test;

	#[actix_web::test]
	async fn test_streaming_json_key_transform_nested() {
		let input = serde_json::json!({
			"@status": "ok",
			"@version": "1.16.1",
			"nested": {
				"@id": "123",
				"name": "test",
				"$text": "inner text",
				"items": [
					{ "@item_id": "456", "$text": "row" }
				]
			}
		});

		let mut out = Vec::new();
		serialize_subsonic_json_into(&input, &mut out).unwrap();
		let actual: serde_json::Value = serde_json::from_slice(&out).unwrap();

		let expected = serde_json::json!({
			"status": "ok",
			"version": "1.16.1",
			"nested": {
				"id": "123",
				"name": "test",
				"value": "inner text",
				"items": [
					{ "item_id": "456", "value": "row" }
				]
			}
		});

		assert_eq!(actual, expected);
	}

	#[actix_web::test]
	async fn queue_xml_matches_nested_serialization() -> Result<(), quick_xml::se::SeError> {
		use crate::api::subsonic::models::{Bookmarks, PlayQueue, Song};

		for indexed in [false, true] {
			let mut response = SubsonicResponseWrapper::ok().response;
			response.xmlns = Some(Cow::Borrowed("http://subsonic.org/restapi"));
			for count in [0, 1, 128] {
				let queue = PlayQueue {
					current: (!indexed).then(|| "123".to_owned()),
					current_index: indexed.then_some(0),
					position: Some(456),
					username: "a&b".to_owned(),
					changed: Cow::Borrowed("1970-01-01T00:00:00Z"),
					changed_by: r#"client "test" /> <x>"#.to_owned(),
					changed_schema: (!indexed).then_some(0),
					entry: Some(vec![
						Song {
							title: "é <entry/> & 'test'".to_owned(),
							isrc: Some(["A&B".to_owned()]),
							..Song::default()
						};
						count
					]),
				};
				if indexed {
					response.play_queue_by_index = Some(queue);
				} else {
					response.play_queue = Some(queue);
				}
				for sibling in [false, true] {
					response.bookmarks = sibling.then(|| Bookmarks {
						bookmark: Vec::new(),
					});
					let expected = quick_xml::se::to_string(&response)?;
					let mut actual = XML_DECLARATION.to_owned();
					serialize_subsonic_xml_into(&mut response, &mut actual)?;
					assert_eq!(&actual[XML_DECLARATION.len()..], expected);
				}
			}
		}
		Ok(())
	}

	#[actix_web::test]
	async fn genres_use_xml_text_and_json_value() {
		use crate::api::subsonic::models::{Genre, Genres};
		let mut wrapper = SubsonicResponseWrapper::ok();
		wrapper.response.genres = Some(Genres {
			genre: Some(vec![Genre {
				value: "R&B".to_owned(),
				song_count: 9,
				album_count: 3,
			}]),
		});
		let mut json = Vec::new();
		serialize_subsonic_json_into(&wrapper, &mut json).expect("genre JSON");
		let parsed: serde_json::Value = serde_json::from_slice(&json).expect("genre object");
		assert_eq!(
			parsed["subsonic-response"]["genres"]["genre"][0]["value"],
			"R&B"
		);
		let req = test::TestRequest::get()
			.uri("/rest/getGenres")
			.to_http_request();
		let response = SubsonicResponder(wrapper).respond_to(&req);
		let xml = to_bytes(response.into_body()).await.expect("genre XML");
		assert!(
			String::from_utf8_lossy(&xml)
				.contains(r#"<genre songCount="9" albumCount="3">R&amp;B</genre>"#)
		);
	}

	#[actix_web::test]
	async fn test_subsonic_responder_xml_output() {
		let wrapper = SubsonicResponseWrapper::ok();
		let req = test::TestRequest::get()
			.uri("/rest/ping?f=xml")
			.to_http_request();

		let resp = SubsonicResponder(wrapper).respond_to(&req);
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

		let body_bytes = to_bytes(resp.into_body()).await.unwrap();
		let body_str = String::from_utf8_lossy(&body_bytes);
		assert!(body_str.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
		assert!(body_str.contains("<subsonic-response xmlns=\"http://subsonic.org/restapi\""));
		assert!(body_str.contains("status=\"ok\""));
	}

	#[actix_web::test]
	async fn test_subsonic_responder_json_output() {
		let wrapper = SubsonicResponseWrapper::ok();
		let req = test::TestRequest::get()
			.uri("/rest/ping?f=json")
			.to_http_request();

		let resp = SubsonicResponder(wrapper).respond_to(&req);
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

		let body_bytes = to_bytes(resp.into_body()).await.unwrap();
		let body_str = String::from_utf8_lossy(&body_bytes);
		assert!(body_str.contains("\"subsonic-response\""));
		assert!(body_str.contains("\"status\":\"ok\""));
		// verify @ was stripped
		assert!(!body_str.contains("\"@status\""));
		assert!(!body_str.contains("xmlns"));
	}

	#[actix_web::test]
	async fn test_subsonic_responder_jsonp_output() {
		let wrapper = SubsonicResponseWrapper::ok();
		let req = test::TestRequest::get()
			.uri("/rest/ping?f=jsonp&callback=myCallback")
			.to_http_request();

		let resp = SubsonicResponder(wrapper).respond_to(&req);
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
		assert_eq!(
			resp.headers()
				.get("X-Content-Type-Options")
				.and_then(|v| v.to_str().ok()),
			Some("nosniff")
		);

		let body_bytes = to_bytes(resp.into_body()).await.unwrap();
		let body_str = String::from_utf8_lossy(&body_bytes);
		assert!(body_str.starts_with("myCallback("));
		assert!(body_str.ends_with(");"));
		assert!(body_str.contains("\"subsonic-response\""));
	}

	#[actix_web::test]
	async fn test_subsonic_responder_jsonp_callback_validation() {
		for valid in ["cb", "_cb_1", "$jq.cb.fn", &"a".repeat(128)] {
			assert!(is_valid_jsonp_callback(valid), "expected valid: {valid}");
			let req = test::TestRequest::get()
				.uri(&format!("/rest/ping?f=jsonp&callback={valid}"))
				.to_http_request();
			let resp = SubsonicResponder(SubsonicResponseWrapper::ok()).respond_to(&req);
			assert_eq!(resp.status(), actix_web::http::StatusCode::OK);
			assert_eq!(
				resp.headers()
					.get("X-Content-Type-Options")
					.and_then(|v| v.to_str().ok()),
				Some("nosniff")
			);
		}

		let req_default = test::TestRequest::get()
			.uri("/rest/ping?f=jsonp")
			.to_http_request();
		let resp_default =
			SubsonicResponder(SubsonicResponseWrapper::ok()).respond_to(&req_default);
		assert_eq!(resp_default.status(), actix_web::http::StatusCode::OK);
		let body_default = to_bytes(resp_default.into_body()).await.unwrap();
		assert!(String::from_utf8_lossy(&body_default).starts_with("subsonicCallback("));

		let req_merged = test::TestRequest::post()
			.uri("/rest/ping")
			.to_http_request();
		req_merged
			.extensions_mut()
			.insert(MergedQueryString("f=jsonp&callback=app.cb_2".to_string()));
		let resp_merged = SubsonicResponder(SubsonicResponseWrapper::ok()).respond_to(&req_merged);
		assert_eq!(resp_merged.status(), actix_web::http::StatusCode::OK);
		let body_merged = to_bytes(resp_merged.into_body()).await.unwrap();
		assert!(String::from_utf8_lossy(&body_merged).starts_with("app.cb_2("));

		let too_long = "a".repeat(129);
		let invalid_cases = [
			"",
			"1startsWithDigit",
			".startsWithDot",
			"endsWithDot.",
			"double..dot",
			"foo.1bar",
			"alert(1)",
			"foo;bar",
			"foo%3Cscript%3E",
			"cb%20with%20space",
			"cb+with+plus",
			too_long.as_str(),
		];
		for invalid in invalid_cases {
			let req = test::TestRequest::get()
				.uri(&format!("/rest/ping?f=jsonp&callback={invalid}"))
				.to_http_request();
			let resp = SubsonicResponder(SubsonicResponseWrapper::ok()).respond_to(&req);
			assert_eq!(
				resp.status(),
				actix_web::http::StatusCode::BAD_REQUEST,
				"expected 400 for callback: {invalid}"
			);
		}

		let req_hpp = test::TestRequest::get()
			.uri("/rest/ping?f=jsonp&callback=validCb&callback=alert(1)")
			.to_http_request();
		let resp_hpp = SubsonicResponder(SubsonicResponseWrapper::ok()).respond_to(&req_hpp);
		assert_eq!(resp_hpp.status(), actix_web::http::StatusCode::BAD_REQUEST);
		let bytes = to_bytes(resp_hpp.into_body())
			.await
			.expect("error response");
		let parsed: serde_json::Value = serde_json::from_slice(&bytes).expect("structured error");
		assert_eq!(parsed["subsonic-response"]["openSubsonic"], true);
		assert_eq!(parsed["subsonic-response"]["error"]["code"], 0);
	}

	#[actix_web::test]
	async fn test_subsonic_lyrics_xml_and_json_serialization() {
		use crate::api::subsonic::models::SubsonicLyrics;

		let lyrics = SubsonicLyrics {
			artist: Some("Daft Punk".to_string()),
			title: Some("Get Lucky".to_string()),
			value: "Like the legend of the phoenix".to_string().into(),
		};

		let xml_req = test::TestRequest::get()
			.uri("/rest/getLyrics?f=xml")
			.to_http_request();
		let xml_resp = SubsonicResponder(SubsonicResponseWrapper::ok().with_lyrics(lyrics.clone()))
			.respond_to(&xml_req);
		assert_eq!(xml_resp.status(), actix_web::http::StatusCode::OK);
		let xml_body =
			String::from_utf8_lossy(&to_bytes(xml_resp.into_body()).await.unwrap()).into_owned();
		assert!(xml_body.contains(
			"<lyrics artist=\"Daft Punk\" title=\"Get Lucky\">Like the legend of the phoenix</lyrics>"
		));
		assert!(!xml_body.contains("value="));

		let json_req = test::TestRequest::get()
			.uri("/rest/getLyrics?f=json")
			.to_http_request();
		let json_resp = SubsonicResponder(SubsonicResponseWrapper::ok().with_lyrics(lyrics))
			.respond_to(&json_req);
		assert_eq!(json_resp.status(), actix_web::http::StatusCode::OK);
		let json_bytes = to_bytes(json_resp.into_body()).await.unwrap();
		let parsed: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
		assert_eq!(
			parsed["subsonic-response"]["lyrics"],
			serde_json::json!({
				"artist": "Daft Punk",
				"title": "Get Lucky",
				"value": "Like the legend of the phoenix"
			})
		);

		let bare_lyrics = SubsonicLyrics {
			artist: None,
			title: None,
			value: "Plain lyrics text".to_string().into(),
		};
		let bare_json_resp =
			SubsonicResponder(SubsonicResponseWrapper::ok().with_lyrics(bare_lyrics))
				.respond_to(&json_req);
		let bare_json_bytes = to_bytes(bare_json_resp.into_body()).await.unwrap();
		let bare_parsed: serde_json::Value = serde_json::from_slice(&bare_json_bytes).unwrap();
		assert_eq!(
			bare_parsed["subsonic-response"]["lyrics"],
			serde_json::json!({ "value": "Plain lyrics text" })
		);
	}

	#[actix_web::test]
	async fn test_subsonic_lyrics_list_xml_and_json_serialization() {
		use crate::api::subsonic::models::{LyricsLine, LyricsList, StructuredLyrics};

		let lyrics_list = LyricsList {
			structured_lyrics: vec![StructuredLyrics {
				display_artist: Some("Daft Punk".to_string()),
				display_title: Some("Get Lucky".to_string()),
				lang: "eng".to_string(),
				synced: true,
				line: vec![
					LyricsLine {
						start: Some(1500),
						value: "Like the legend of the phoenix".to_string(),
					},
					LyricsLine {
						start: None,
						value: "Unsynced line".to_string(),
					},
				],
			}],
		};

		let xml_req = test::TestRequest::get()
			.uri("/rest/getLyricsBySongId?f=xml")
			.to_http_request();
		let xml_resp =
			SubsonicResponder(SubsonicResponseWrapper::ok().with_lyrics_list(lyrics_list.clone()))
				.respond_to(&xml_req);
		assert_eq!(xml_resp.status(), actix_web::http::StatusCode::OK);
		let xml_body =
			String::from_utf8_lossy(&to_bytes(xml_resp.into_body()).await.unwrap()).into_owned();
		assert!(xml_body.contains(
			"<lyricsList><structuredLyrics displayArtist=\"Daft Punk\" displayTitle=\"Get Lucky\" lang=\"eng\" synced=\"true\"><line start=\"1500\">Like the legend of the phoenix</line><line>Unsynced line</line></structuredLyrics></lyricsList>"
		));

		let json_req = test::TestRequest::get()
			.uri("/rest/getLyricsBySongId?f=json")
			.to_http_request();
		let json_resp =
			SubsonicResponder(SubsonicResponseWrapper::ok().with_lyrics_list(lyrics_list))
				.respond_to(&json_req);
		assert_eq!(json_resp.status(), actix_web::http::StatusCode::OK);
		let json_bytes = to_bytes(json_resp.into_body()).await.unwrap();
		let parsed: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
		assert_eq!(
			parsed["subsonic-response"]["lyricsList"],
			serde_json::json!({
				"structuredLyrics": [
					{
						"displayArtist": "Daft Punk",
						"displayTitle": "Get Lucky",
						"lang": "eng",
						"synced": true,
						"line": [
							{ "start": 1500, "value": "Like the legend of the phoenix" },
							{ "value": "Unsynced line" }
						]
					}
				]
			})
		);
	}

	#[actix_web::test]
	async fn test_subsonic_error_response_wrapper() {
		let err_wrapper = SubsonicResponseWrapper::error(70, "Resource not found");
		assert_eq!(err_wrapper.response.status, "failed");
		assert!(err_wrapper.response.error.is_some());

		let err = err_wrapper.response.error.unwrap();
		assert_eq!(err.code, 70);
		assert_eq!(err.message, "Resource not found");
	}

	#[actix_web::test]
	async fn test_subsonic_indexes_and_search_xml_attribute_serialization() {
		use crate::api::subsonic::models::{Index, Indexes, SearchResult3};

		let mut wrapper = SubsonicResponseWrapper::ok();
		wrapper.response.indexes = Some(Indexes {
			last_modified: 1600000000000,
			ignored_articles: Some(Cow::Borrowed("The A An")),
			index: vec![Index {
				name: Cow::Borrowed("D"),
				artist: vec![],
			}],
		});
		wrapper.response.search_result3 = Some(SearchResult3 {
			artist: None,
			album: None,
			song: None,
		});

		let req = test::TestRequest::get()
			.uri("/rest/getIndexes?f=xml")
			.to_http_request();
		let resp = SubsonicResponder(wrapper).respond_to(&req);
		assert_eq!(resp.status(), actix_web::http::StatusCode::OK);

		let body_bytes = to_bytes(resp.into_body()).await.unwrap();
		let body_str = String::from_utf8_lossy(&body_bytes);
		assert!(body_str.contains("<indexes lastModified=\"1600000000000\""));
		assert!(body_str.contains("ignoredArticles=\"The A An\""));
		assert!(body_str.contains("<searchResult3"));
	}

	#[actix_web::test]
	async fn test_subsonic_directory_child_enum_and_song_json_xml_parity() {
		use crate::api::subsonic::models::{Album, Artist, Child, Directory, ReplayGain, Song};

		let song = Song {
			id: "10".to_string(),
			parent: "20".to_string(),
			title: "Track".to_string(),
			album: "Album".to_string(),
			artist: "Artist".to_string(),
			is_dir: false,
			is_video: false,
			type_: Cow::Borrowed("music"),
			cover_art: "cov-1".to_string(),
			duration: 180,
			bit_rate: 1411,
			track: 1,
			album_id: "20".to_string(),
			artist_id: "30".to_string(),
			size: 0,
			suffix: Cow::Borrowed("flac"),
			content_type: Cow::Borrowed("audio/flac"),
			year: Some(2024),
			media_type: Cow::Borrowed("song"),
			starred: None,
			path: Some("tidal/track/10".to_string()),

			disc_number: Some(1),
			created: Some("2024-01-01T00:00:00+00:00".to_string()),
			explicit_status: Some(Cow::Borrowed("clean")),
			replay_gain: Some(ReplayGain {
				track_gain: None,
				track_peak: Some(0.95),
				album_gain: Some(-7.2),
				album_peak: None,
			}),
			..Default::default()
		};
		let album = Album {
			id: "20".to_string(),
			is_dir: true,
			name: "Album".to_string(),
			media_type: Cow::Borrowed("album"),
			artist: "Artist".to_string(),
			artist_id: "30".to_string(),
			cover_art: "cov-1".to_string(),
			song_count: 1,
			duration: 180,
			created: "2024-01-01T00:00:00+00:00".to_string(),
			year: Some(2024),
			starred: None,
			explicit_status: Some(Cow::Borrowed("clean")),
			song: None,
			..Default::default()
		};
		let artist = Artist {
			id: "30".to_string(),
			name: "Artist".to_string(),
			cover_art: "art-1".to_string(),
			album_count: 2,
			starred: None,
			artist_image_url: None,
			stats: Default::default(),
			roles: Default::default(),
			album: None,
		};

		let mut wrapper = SubsonicResponseWrapper::ok();
		wrapper.response.directory = Some(Directory {
			id: Cow::Borrowed("1"),
			parent: None,
			name: Cow::Borrowed("Tidal"),
			child: Some(vec![
				Child::from_artist(artist, "1"),
				Child::from_album(album, "30"),
				Child::from_song(song, "20"),
			]),
			..Directory::default()
		});

		let json_req = test::TestRequest::get()
			.uri("/rest/getMusicDirectory?f=json")
			.to_http_request();
		let json_resp = SubsonicResponder(wrapper).respond_to(&json_req);
		assert_eq!(json_resp.status(), actix_web::http::StatusCode::OK);
		let json_bytes = to_bytes(json_resp.into_body()).await.unwrap();
		let body_text = std::str::from_utf8(&json_bytes).unwrap();
		assert!(!body_text.contains("\"@"));
		assert!(!body_text.contains("\"$text\""));

		let parsed: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
		let dir = &parsed["subsonic-response"]["directory"];
		assert_eq!(dir["id"], "1");
		assert_eq!(dir["name"], "Tidal");
		assert_eq!(dir["child"][0]["isDir"], true);
		assert_eq!(dir["child"][0]["artistId"], "30");
		assert_eq!(dir["child"][1]["explicitStatus"], "clean");
		assert_eq!(dir["child"][2]["contentType"], "audio/flac");
		assert_eq!(dir["child"][2]["suffix"], "flac");
		assert_eq!(dir["child"][2]["replayGain"]["albumGain"], -7.2);
		assert_eq!(dir["child"][2]["replayGain"]["trackPeak"], 0.95);
		assert!(dir["child"][2]["replayGain"].get("trackGain").is_none());
	}

	fn legacy_strip_at_prefix(val: &mut serde_json::Value) {
		match val {
			serde_json::Value::Object(map) => {
				if map.keys().any(|k| k.starts_with('@') || k == "$text") {
					let old_map = std::mem::take(map);
					for (mut k, mut v) in old_map {
						legacy_strip_at_prefix(&mut v);
						if k == "$text" {
							k = "value".to_string();
						} else if k.starts_with('@') {
							k.remove(0);
						}
						map.insert(k, v);
					}
				} else {
					for v in map.values_mut() {
						legacy_strip_at_prefix(v);
					}
				}
			}
			serde_json::Value::Array(arr) => {
				for v in arr {
					legacy_strip_at_prefix(v);
				}
			}
			_ => {}
		}
	}

	#[::core::prelude::v1::test]
	fn test_streaming_json_matches_legacy_dom_strip_byte_for_byte() {
		use crate::api::subsonic::models::{
			Album, Artist, Child, Directory, Genre, Genres, Index, Indexes, License, LyricsLine,
			LyricsList, MusicFolder, MusicFolders, OpenSubsonicExtension, PlayQueue, Playlist,
			ReplayGain, Song, Starred, StructuredLyrics, SubsonicLyrics, User,
		};

		let song = Song {
			id: "100".to_string(),
			parent: "200".to_string(),
			title: "Get Lucky".to_string(),
			album: "Random Access Memories".to_string(),
			artist: "Daft Punk".to_string(),
			is_dir: false,
			is_video: false,
			type_: Cow::Borrowed("music"),
			cover_art: "cov-uuid".to_string(),
			duration: 248,
			bit_rate: 1411,
			track: 8,
			album_id: "200".to_string(),
			artist_id: "300".to_string(),
			size: 0,
			suffix: Cow::Borrowed("flac"),
			content_type: Cow::Borrowed("audio/flac"),
			year: Some(2013),
			media_type: Cow::Borrowed("song"),
			starred: Some("2025-01-01T00:00:00+00:00".to_string()),
			path: Some("tidal/track/100".to_string()),

			disc_number: Some(1),
			created: Some("2013-05-17T00:00:00+00:00".to_string()),
			explicit_status: Some(Cow::Borrowed("clean")),
			replay_gain: Some(ReplayGain {
				track_gain: None,
				track_peak: Some(0.98),
				album_gain: Some(-8.6),
				album_peak: None,
			}),
			..Default::default()
		};
		let album = Album {
			id: "200".to_string(),
			is_dir: true,
			name: "Random Access Memories".to_string(),
			media_type: Cow::Borrowed("album"),
			artist: "Daft Punk".to_string(),
			artist_id: "300".to_string(),
			cover_art: "cov-uuid".to_string(),
			song_count: 1,
			duration: 248,
			created: "2013-05-17T00:00:00+00:00".to_string(),
			year: Some(2013),
			starred: None,
			explicit_status: Some(Cow::Borrowed("clean")),
			song: Some(vec![song.clone()]),
			..Default::default()
		};
		let artist = Artist {
			id: "300".to_string(),
			name: "Daft Punk".to_string(),
			cover_art: "art-uuid".to_string(),
			album_count: 4,
			starred: None,
			artist_image_url: Some(
				"https://resources.tidal.com/images/art/uuid/750x750.jpg".into(),
			),
			stats: Default::default(),
			roles: Default::default(),
			album: None,
		};

		let mut wrapper = SubsonicResponseWrapper::ok();
		wrapper.response.license = Some(License { valid: true });
		wrapper.response.open_subsonic_extensions = Some(Cow::Owned(vec![OpenSubsonicExtension {
			name: Cow::Borrowed("songLyrics"),
			versions: Cow::Borrowed(&[1]),
		}]));
		wrapper.response.music_folders = Some(MusicFolders {
			music_folder: vec![MusicFolder {
				id: 1,
				name: Cow::Borrowed("Tidal"),
			}],
		});
		wrapper.response.genres = Some(Genres {
			genre: Some(vec![Genre {
				value: "Electronic".to_string(),
				song_count: 1,
				album_count: 1,
			}]),
		});
		wrapper.response.user = Some(User {
			username: "alice".to_string(),
			admin_role: false,
			settings_role: false,
			download_role: true,
			upload_role: false,
			playlist_role: true,
			cover_art_role: true,
			comment_role: false,
			podcast_role: false,
			stream_role: true,
			jukebox_role: false,
			share_role: false,
			scrobbling_enabled: true,
			video_conversion_role: false,
			folder: [1],
		});
		wrapper.response.indexes = Some(Indexes {
			last_modified: 1700000000000,
			ignored_articles: Some(Cow::Borrowed("")),
			index: vec![Index {
				name: Cow::Borrowed("D"),
				artist: vec![artist.clone()],
			}],
		});
		wrapper.response.starred2 = Some(Starred {
			artist: vec![artist.clone()],
			album: vec![album.clone()],
			song: vec![song.clone()],
		});
		wrapper.response.playlist = Some(Playlist {
			id: "pl-1".to_string(),
			name: "Mix".to_string(),
			owner: Some(Cow::Borrowed("Tidal")),
			public: Some(false),
			readonly: false,
			song_count: 1,
			duration: 248,
			created: Cow::Borrowed("1970-01-01T00:00:00Z"),
			changed: None,
			cover_art: None,
			comment: Some("desc".to_string()),
			entry: Some(vec![song.clone()]),
		});
		wrapper.response.play_queue = Some(PlayQueue {
			current: Some("100".to_string()),
			position: Some(5000),
			username: "alice".to_string(),
			changed: Cow::Borrowed("1970-01-01T00:00:00+00:00"),
			current_index: None,
			changed_by: String::new(),
			changed_schema: Some(0),
			entry: Some(vec![song.clone()]),
		});
		wrapper.response.lyrics = Some(SubsonicLyrics {
			artist: Some("Daft Punk".to_string()),
			title: Some("Get Lucky".to_string()),
			value: "We're up all night".to_string().into(),
		});
		wrapper.response.lyrics_list = Some(LyricsList {
			structured_lyrics: vec![StructuredLyrics {
				display_artist: Some("Daft Punk".to_string()),
				display_title: Some("Get Lucky".to_string()),
				lang: "eng".to_string(),
				synced: true,
				line: vec![
					LyricsLine {
						start: Some(1000),
						value: "First".to_string(),
					},
					LyricsLine {
						start: None,
						value: "Second".to_string(),
					},
				],
			}],
		});
		wrapper.response.directory = Some(Directory {
			id: Cow::Borrowed("1"),
			parent: None,
			name: Cow::Borrowed("Tidal"),
			child: Some(vec![
				Child::from_artist(artist, Cow::Borrowed("1")),
				Child::from_album(album, "300"),
				Child::from_song(song, "200"),
			]),
			..Directory::default()
		});

		let mut streamed = Vec::with_capacity(estimate_response_capacity(&wrapper.response));
		serialize_subsonic_json_into(&wrapper, &mut streamed).unwrap();
		let streamed_str = std::str::from_utf8(&streamed).unwrap();
		assert!(
			streamed_str.starts_with(concat!(
				r#"{"subsonic-response":{"serverVersion":""#,
				env!("CARGO_PKG_VERSION"),
				r#" (tidal)","status":"ok","type":"tidal-subsonic","version":"1.16.1","openSubsonic":true,"#
			)),
			"streaming serializer preserves struct field order without preserve_order: {streamed_str}"
		);

		let streamed_val: serde_json::Value = serde_json::from_slice(&streamed).unwrap();
		let mut legacy_val = serde_json::to_value(&wrapper).unwrap();
		legacy_strip_at_prefix(&mut legacy_val);

		assert_eq!(streamed_val, legacy_val);
	}
}
