// 7-Zip native Liquid Glass extract & compress menu (auto-discovers trusted local 7-Zip path)
$z7_hk = reg.get('HKLM\SOFTWARE\7-Zip', 'Path')
$z7_hk_ok = !str.empty(z7_hk) && !str.starts(z7_hk, '\\') && !str.starts(z7_hk, '/')
$z7_cu = reg.get('HKCU\SOFTWARE\7-Zip', 'Path')
$z7_cu_ok = !str.empty(z7_cu) && !str.starts(z7_cu, '\\') && !str.starts(z7_cu, '/')
$z7_dir = if(z7_hk_ok && path.exists(path.join(z7_hk, '7zG.exe')), z7_hk, if(path.exists('C:\Program Files\7-Zip\7zG.exe'), 'C:\Program Files\7-Zip', if(z7_cu_ok && path.exists(path.join(z7_cu, '7zG.exe')), z7_cu, '')))
$z7g = if(str.empty(z7_dir), '', path.join(z7_dir, '7zG.exe'))
$z7fm = if(str.empty(z7_dir), '', path.join(z7_dir, '7zFM.exe'))
$has_7z = !str.empty(z7g) && path.exists(z7g)

// Remove duplicate legacy 7-Zip COM handler when native glass 7-Zip menu is active
modify(type='file|dir' where=has_7z find='7-Zip' vis=vis.remove)

menu(where=has_7z type='file|dir' mode='multiple' title='7-Zip' image=z7fm sep='both')
{
	// Escape trailing backslash on drive roots (e.g. `D:\` -> `D:\\`) so MSVCRT quote parsing stays intact
	$safe_parent = if(str.ends(sel.parent, '\\'), sel.parent + '\\', sel.parent)
	// Sanitize archive stem so `..` segments cannot escape into parent directories
	$safe_title_raw = str.trim(str.replace(str.replace(str.replace(sel.title, '..', '_'), '\\', '_'), '/', '_'), '. ')
	$safe_title = if(str.empty(safe_title_raw), 'extracted', safe_title_raw)
	$arc_name_raw = if(sel.count > 1, sel.parent.name, safe_title)
	$arc_name = if(str.empty(arc_name_raw), 'archive', str.replace(arc_name_raw, '..', '_'))

	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='解压到当前文件夹'
		image=\uE118
		cmd=z7g
		args='x "' + sel.path + '" -o"' + safe_parent + '"')
	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='解压到 ' + safe_title + ' 文件夹'
		image=\uE197
		cmd=z7g
		args='x "' + sel.path + '" -o"' + path.join(sel.parent, safe_title) + '"')
	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='用 7-Zip 打开压缩包'
		image=z7fm
		cmd=z7fm
		args='"' + sel.path + '"')
	item(type='file' mode='single'
		find='.zip|.7z|.rar|.tar|.gz|.tgz|.bz2|.xz|.iso|.cab|.wim|.zst|.jar|.apk|.lzma|.001'
		title='测试压缩包'
		image=\uE0E7
		sep='after'
		cmd=z7g
		args='t "' + sel.path + '"')

	item(mode='multiple'
		title='压缩为 "' + arc_name + '.zip"'
		image=\uE118
		cmd=z7g
		args='a -tzip "' + path.join(sel.parent, arc_name + '.zip') + '" ' + sel(true))
	item(mode='multiple'
		title='压缩为 "' + arc_name + '.7z"'
		image=\uE118
		cmd=z7g
		args='a -t7z "' + path.join(sel.parent, arc_name + '.7z') + '" ' + sel(true))
}
