// Hardened 7-Zip native Liquid Glass extract & compress menu:
// - Rejects UNC, traversal, quote-injected, and untrusted HKCU 7-Zip registry paths.
// - Sanitizes embedded quotes, avoids trailing backslash quote-escape on drive roots (e.g. `C:\` -> `C:\.`),
//   and inserts `--` before positional paths so filenames starting with `-` or `@` cannot be parsed as flags.
$z7_hk_raw = reg.get('HKLM\SOFTWARE\7-Zip', 'Path')
$z7_hk_ok = !str.empty(z7_hk_raw) && !str.starts(z7_hk_raw, '\\') && !str.starts(z7_hk_raw, '//') && !str.contains(z7_hk_raw, '..') && !str.contains(z7_hk_raw, '"') && path.exists(path.join(z7_hk_raw, '7zG.exe'))
$z7_cu_raw = reg.get('HKCU\SOFTWARE\7-Zip', 'Path')
$z7_cu_trusted = str.starts(z7_cu_raw, 'C:\Program Files\') || str.starts(z7_cu_raw, 'C:\Program Files (x86)\')
$z7_cu_ok = !str.empty(z7_cu_raw) && !str.starts(z7_cu_raw, '\\') && !str.starts(z7_cu_raw, '//') && !str.contains(z7_cu_raw, '..') && !str.contains(z7_cu_raw, '"') && z7_cu_trusted && path.exists(path.join(z7_cu_raw, '7zG.exe'))
$z7_dir = if(z7_hk_ok, z7_hk_raw, if(z7_cu_ok, z7_cu_raw, 'C:\Program Files\7-Zip'))
$z7g = path.join(z7_dir, '7zG.exe')
$z7fm = path.join(z7_dir, '7zFM.exe')
$has_7z = path.exists(z7g)

// Remove duplicate legacy 7-Zip COM handler when native glass 7-Zip menu is active
modify(type='file|dir' where=has_7z find='7-Zip' vis=vis.remove)

menu(where=has_7z type='file|dir' mode='multiple' title='7-Zip' image=z7fm sep='both')
{
	$safe_path_raw = str.replace(sel.path, '"', '')
	$safe_path = if(str.ends(safe_path_raw, '\'), safe_path_raw + '.', safe_path_raw)
	$safe_parent_raw = str.replace(sel.parent, '"', '')
	$safe_parent = if(str.ends(safe_parent_raw, '\'), safe_parent_raw + '.', safe_parent_raw)
	$safe_title_raw = str.replace(str.replace(str.replace(str.replace(sel.title, '"', ''), '\', ''), '/', ''), ':', '')
	$safe_title = if(str.empty(safe_title_raw) || safe_title_raw == '.' || safe_title_raw == '..', 'archive', safe_title_raw)
	$arc_name_raw = if(sel.count > 1, sel.parent.name, sel.title)
	$arc_name_clean = str.replace(str.replace(str.replace(str.replace(arc_name_raw, '"', ''), '\', ''), '/', ''), ':', '')
	$arc_name = if(str.empty(arc_name_clean) || arc_name_clean == '.' || arc_name_clean == '..', 'archive', arc_name_clean)
	$extract_dir_raw = path.join(safe_parent_raw, safe_title)
	$extract_dir = if(str.ends(extract_dir_raw, '\'), extract_dir_raw + '.', extract_dir_raw)
	$zip_out = path.join(safe_parent_raw, arc_name + '.zip')
	$z7_out = path.join(safe_parent_raw, arc_name + '.7z')
	$safe_sel = str.replace(sel(true), '\"', '\."')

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
		where=!str.starts(safe_path, '-')
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='用 7-Zip 打开压缩包'
		image=z7fm
		cmd=z7fm
		args='"' + safe_path + '"')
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
		args='a -tzip -- "' + zip_out + '" ' + safe_sel)
	item(mode='multiple'
		title='压缩为 "' + arc_name + '.7z"'
		image=\uE118
		cmd=z7g
		args='a -t7z -- "' + z7_out + '" ' + safe_sel)
}
