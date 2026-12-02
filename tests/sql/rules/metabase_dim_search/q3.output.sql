SELECT
  `kwords`.`sites`.`id` AS `content_site_id`,
  `kwords`.`sites`.`name` AS `table_27__name`
FROM
  `kwords`.`sites`
WHERE
  `kwords`.`sites`.`company_id` = '533228c0-093b-4353-8c03-467b79f5dba9'
  AND `positionCaseInsensitiveUTF8` (`kwords`.`sites`.`name`, 'pop') > 0
GROUP BY
  `kwords`.`sites`.`id`,
  `kwords`.`sites`.`name`
ORDER BY
  `kwords`.`sites`.`name` ASC,
  `kwords`.`sites`.`id` ASC
LIMIT
  1000
