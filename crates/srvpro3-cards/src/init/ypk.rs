use std::{collections::HashMap, fs::{File, Metadata}, io::Read, path::Path};
use anyhow::{Context, Error, ensure};
use zip::{ZipArchive, read::ZipFile};
use ygopro_cdb_reader::Card;

use super::{CardsSnapshot, cdb, lflist};

#[derive(Debug)]
pub struct YPK {
	scripts: HashMap<String, Vec<u8>>,
}

impl YPK {
	pub fn script(&self, name: &str) -> Option<&[u8]> {
		self.scripts.get(name).map(Vec::as_slice)
	}
}

pub fn read(snapshot: &mut CardsSnapshot, path: &Path) -> Result<(), Error> {
	let source: String = path.to_string_lossy().into_owned();
	let file: File = File::open(path)?;
	let metadata: Metadata = file.metadata()?;
	let mut archive: ZipArchive<File> = ZipArchive::new(file)?;
	let mut scripts: HashMap<String, Vec<u8>> = HashMap::new();

	for index in 0..archive.len() {
		let mut file: ZipFile<'_> = archive.by_index(index)
			.with_context(|| format!("读取卡包条目 {index}"))?;
		if file.is_dir() { continue; }

		let name: String = file.name().to_owned();
		if name.starts_with("script/") && name.ends_with(".lua") {
			// 脚本读至末尾并校验 CRC，保存字节以免后续同名上传改写已生效的脚本。
			let mut content: Vec<u8> = Vec::new();
			file.read_to_end(&mut content).with_context(|| format!("读取脚本 {name}"))?;
			scripts.insert(name, content);
		} else if !name.contains('/') {
			if name.ends_with("lflist.conf") {
				let mut content: String = String::new();
				file.read_to_string(&mut content).with_context(|| format!("读取禁限卡表 {name}"))?;
				lflist::read(&mut snapshot.lflists, content).with_context(|| format!("加载禁限卡表 {name}"))?;
			} else if name.ends_with(".cdb") {
				let mut content: Vec<u8> = Vec::new();
				file.read_to_end(&mut content).with_context(|| format!("读取卡库 {name}"))?;
				let cards: Vec<Card> = cdb::read_buffer(content).with_context(|| format!("解析卡库 {name}"))?;
				for card in cards {
					snapshot.sources.insert(card.code, source.clone());
					snapshot.cards.insert(card.code, card);
				}
			}
		}
	}

	let current: Metadata = archive.into_inner().metadata()?;
	ensure!(metadata.len() == current.len() && metadata.modified()? == current.modified()?,
		"卡包在加载期间发生变化，请等待上传完成后重试");
	snapshot.packs.push(YPK { scripts });
	Ok(())
}
