settings
{
	priority = 1
	exclude.where = !process.is_explorer && process.name != 'macexplorer' && process.name != 'macexplorer.exe'
	showdelay = 120
	modify.remove.duplicate = 1
	tip.enabled = true
}

import 'imports/theme.nss'
import 'imports/images.nss'
import 'imports/modify.nss'

// Hardened 7-Zip native Liquid Glass extract & compress menu:
// - Sanitizes embedded quotes, avoids trailing backslash quote-escape on drive roots (e.g. `C:\` -> `C:\.`),
//   and inserts `--` before positional paths so filenames starting with `-` or `@` cannot be parsed as flags.
$z7_hk = reg.get('HKLM\SOFTWARE\7-Zip', 'Path')
$z7_cu = reg.get('HKCU\SOFTWARE\7-Zip', 'Path')
$z7_dir = if(path.exists(path.join(z7_hk, '7zG.exe')), z7_hk, if(path.exists(path.join(z7_cu, '7zG.exe')), z7_cu, 'C:\Program Files\7-Zip'))
$z7g = path.join(z7_dir, '7zG.exe')
$z7fm = path.join(z7_dir, '7zFM.exe')
$has_7z = path.exists(z7g)

modify(type='file|dir' where=has_7z find='7-Zip' vis=vis.remove)

menu(where=has_7z type='file|dir' mode='multiple' title='7-Zip' image=z7fm sep='both')
{
	$safe_path = str.replace(sel.path, '"', '')
	$safe_parent_raw = str.replace(sel.parent, '"', '')
	$safe_parent = if(str.ends(safe_parent_raw, '\'), safe_parent_raw + '.', safe_parent_raw)
	$safe_title = str.replace(sel.title, '"', '')
	$arc_name_raw = if(sel.count > 1, sel.parent.name, sel.title)
	$arc_name = str.replace(arc_name_raw, '"', '')
	$extract_dir_raw = path.join(safe_parent_raw, safe_title)
	$extract_dir = if(str.ends(extract_dir_raw, '\'), extract_dir_raw + '.', extract_dir_raw)
	$zip_out = path.join(safe_parent_raw, arc_name + '.zip')
	$z7_out = path.join(safe_parent_raw, arc_name + '.7z')

	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='解压到当前文件夹'
		image=\uE118
		cmd=z7g
		args='x -o"' + safe_parent + '" -- "' + safe_path + '"')
	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='解压到 ' + safe_title + ' 文件夹'
		image=\uE197
		cmd=z7g
		args='x -o"' + extract_dir + '" -- "' + safe_path + '"')
	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='用 7-Zip 打开压缩包'
		image=z7fm
		cmd=z7fm
		args='-- "' + safe_path + '"')
	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='测试压缩包'
		image=\uE0E7
		sep='after'
		cmd=z7g
		args='t -- "' + safe_path + '"')

	item(mode='multiple'
		title='压缩为 "' + arc_name + '.zip"'
		image=\uE118
		cmd=z7g
		args='a -tzip -- "' + zip_out + '" ' + sel(true))
	item(mode='multiple'
		title='压缩为 "' + arc_name + '.7z"'
		image=\uE118
		cmd=z7g
		args='a -t7z -- "' + z7_out + '" ' + sel(true))
}

menu(mode='multiple' title='更多工具' image=icon.more_options)
{
}
